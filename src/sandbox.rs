use crate::{
    api,
    config::{Limits, Network, View},
    state::{self, gid, uid},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
use std::{
    collections::BTreeMap,
    env, fs, io,
    os::unix::{
        fs::FileTypeExt,
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

pub const BWRAP: &str = "/usr/bin/bwrap";
pub const BROKER: &str = "/run/hpcbox/slurm.sock";
pub const BIN: &str = "/box/bin/hpcbox";
pub const SCRIPT: &str = "/box/payload.sh";

/// Host-created sockets in a temporary directory. Each session gets fresh endpoints.
pub struct Sockets {
    pub dir: state::Temporary,
    pub ports: Vec<u16>,
    pub slurm: bool,
    pub mcp: bool,
}

#[derive(Serialize, Deserialize)]
struct Init {
    limits: Limits,
    ports: Vec<u16>,
}

pub struct Sandbox<'a> {
    pub view: &'a View,
    pub home: &'a Path,
    pub network: Network,
    /// None = CPU, Some(0) = local allocation, Some(n) = batch allocation of n GPUs.
    pub gpus: Option<u32>,
    pub limits: &'a Limits,
    pub sockets: Option<&'a Sockets>,
    pub script: Option<&'a Path>,
    pub env: &'a BTreeMap<String, String>,
}

fn nvidia(cmd: &mut Command, expected: u32) -> Result<()> {
    ensure!(
        env::var_os("SLURM_JOB_ID").is_some(),
        "GPU access requires a Slurm GPU allocation"
    );
    let ids = env::var("SLURM_STEP_GPUS")
        .or_else(|_| env::var("SLURM_JOB_GPUS"))
        .context("missing SLURM_STEP_GPUS or SLURM_JOB_GPUS")?;
    let devices = ids
        .split(',')
        .map(str::parse::<u32>)
        .collect::<Result<std::collections::BTreeSet<_>, _>>()
        .context(
            "GPU support requires numeric NVIDIA device IDs; MIG/UUID allocations are unsupported",
        )?;
    ensure!(
        !devices.is_empty() && (expected == 0 || devices.len() == expected as usize),
        "GPU allocation size mismatch"
    );
    for path in devices
        .into_iter()
        .map(|i| format!("/dev/nvidia{i}"))
        .chain(["/dev/nvidiactl", "/dev/nvidia-uvm"].map(String::from))
    {
        ensure!(
            fs::metadata(&path)
                .with_context(|| format!("missing {path}"))?
                .file_type()
                .is_char_device(),
            "invalid GPU device {path}"
        );
        cmd.args(["--dev-bind", &path, &path]);
    }
    for dir in [
        "/sys/devices",
        "/sys/bus/pci",
        "/sys/class/drm",
        "/sys/module/nvidia",
        // libcuda checks whether UVM is loaded before opening /dev/nvidia-uvm.
        // A missing initstate makes the driver try to load the host module.
        "/sys/module/nvidia_uvm/initstate",
    ] {
        cmd.args(["--ro-bind-try", dir, dir]);
    }
    cmd.env(
        "CUDA_VISIBLE_DEVICES",
        env::var("CUDA_VISIBLE_DEVICES").unwrap_or(ids),
    );
    Ok(())
}

fn system(cmd: &mut Command, scratch: &Path, network: Network) -> Result<()> {
    // On disk. A tmpfs would use up the memory of the surrounding Slurm job.
    let tmp = scratch.join("tmp");
    fs::create_dir(&tmp)?;
    cmd.env_clear()
        .env("HOME", "/home/box")
        .env("USER", "box")
        .env("LOGNAME", "box")
        .env("SHELL", "/bin/bash")
        .env("LANG", "C.UTF-8")
        .env("TMPDIR", "/tmp")
        .env("TERM", "xterm-256color")
        .args([
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--hostname",
            "hpcbox",
            "--new-session",
            "--die-with-parent",
            "--cap-drop",
            "ALL",
            "--ro-bind",
            "/usr",
            "/usr",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--dir",
            "/run/hpcbox",
            "--dir",
            "/var",
            "--symlink",
            "../tmp",
            "/var/tmp",
            "--symlink",
            "../run",
            "/var/run",
            "--bind",
        ])
        .arg(tmp)
        .arg("/tmp");
    for p in ["/bin", "/sbin", "/lib", "/lib64", "/lib32"] {
        if let Ok(target) = fs::read_link(p) {
            cmd.arg("--symlink").arg(target).arg(p);
        } else if Path::new(p).is_dir() {
            cmd.args(["--ro-bind", p, p]);
        }
    }
    for p in [
        "/etc/ld.so.cache",
        "/etc/alternatives",
        "/etc/localtime",
        "/etc/ssl/certs",
        "/etc/pki/tls/certs",
        "/etc/pki/ca-trust/extracted/pem",
        "/etc/fonts",
        "/etc/mime.types",
    ] {
        if Path::new(p).try_exists()? {
            cmd.arg("--ro-bind").arg(fs::canonicalize(p)?).arg(p);
        }
    }
    let mut files = vec![
        (
            "passwd",
            format!("box:x:{}:{}:sandbox:/home/box:/bin/bash\n", uid(), gid()),
        ),
        ("group", format!("box:x:{}:\n", gid())),
        (
            "nsswitch.conf",
            "passwd: files\ngroup: files\nhosts: files dns\n".into(),
        ),
    ];
    if network == Network::None {
        cmd.arg("--unshare-net");
        files.push((
            "hosts",
            "127.0.0.1 localhost hpcbox\n::1 localhost\n".into(),
        ));
    } else {
        for p in ["/etc/resolv.conf", "/etc/hosts"] {
            cmd.arg("--ro-bind").arg(fs::canonicalize(p)?).arg(p);
        }
    }
    for (name, value) in files {
        let f = scratch.join(name);
        fs::write(&f, value)?;
        cmd.arg("--ro-bind").arg(f).arg(format!("/etc/{name}"));
    }
    Ok(())
}

impl Sandbox<'_> {
    pub fn execute(&self, argv: &[String]) -> Result<i32> {
        self.execute_with(argv, || Ok(()))
    }

    pub fn execute_with(&self, argv: &[String], tick: impl FnMut() -> Result<()>) -> Result<i32> {
        let sig = Arc::new(AtomicUsize::new(0));
        for n in [SIGHUP, SIGINT, SIGQUIT, SIGTERM] {
            signal_hook::flag::register_usize(n, sig.clone(), n as usize)?;
        }
        let mut child = self.spawn(argv, None)?;
        supervise(&mut child.child, self.limits.timeout_secs, sig, tick)
    }

    pub fn spawn(&self, argv: &[String], pipes: Option<(Stdio, Stdio)>) -> Result<Running> {
        ensure!(!argv.is_empty(), "missing command");
        let scratch = state::temporary()?;
        let mut cmd = Command::new(BWRAP);
        system(&mut cmd, scratch.path(), self.network)?;
        let init = Init {
            limits: self.limits.clone(),
            ports: self.sockets.map(|s| s.ports.clone()).unwrap_or_default(),
        };
        let manifest = scratch.path().join("init.json");
        fs::write(&manifest, serde_json::to_vec(&init)?)?;
        cmd.arg("--ro-bind")
            .arg(env::current_exe()?)
            .arg(BIN)
            .arg("--ro-bind")
            .arg(manifest)
            .arg("/box/init.json")
            .arg("--bind")
            .arg(self.home)
            .arg("/home/box");
        if let Some(job) = self.script {
            cmd.arg("--ro-bind").arg(job).arg(SCRIPT);
        }
        for m in self.view.all() {
            cmd.arg(if m.writable { "--bind" } else { "--ro-bind" })
                .arg(&m.source)
                .arg(&m.target);
        }
        if let Some(s) = self.sockets {
            if s.mcp {
                cmd.arg("--ro-bind")
                    .arg(s.dir.path().join("mcp.sock"))
                    .arg("/run/hpcbox/mcp.sock");
            }
            if s.slurm {
                cmd.arg("--ro-bind")
                    .arg(s.dir.path().join("slurm.sock"))
                    .arg(BROKER);
            }
            for port in &s.ports {
                cmd.arg("--ro-bind")
                    .arg(s.dir.path().join(api::filename(*port)))
                    .arg(api::socket(*port));
            }
        }
        let mut path: Vec<PathBuf> = vec!["/box/bin".into()];
        path.extend(self.view.path_prepend.clone());
        path.extend(["/tools", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
        cmd.envs(self.env)
            .env("PATH", env::join_paths(path)?)
            .env("HPCBOX_WORKSPACE", &self.view.workspace.target);
        if let Some(n) = self.gpus {
            nvidia(&mut cmd, n)?;
        }
        cmd.args(["--remount-ro", "/", "--chdir"])
            .arg(&self.view.workspace.target)
            .args(["--", BIN, "__enter", "--"])
            .args(argv);
        if let Some((input, output)) = pipes {
            cmd.stdin(input).stdout(output);
        }
        let child = cmd
            .spawn()
            .with_context(|| format!("cannot start {BWRAP}; refusing to run without isolation"))?;
        Ok(Running {
            child,
            _scratch: scratch,
        })
    }
}

pub struct Running {
    pub child: Child,
    _scratch: state::Temporary,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
}

fn supervise(
    child: &mut Child,
    timeout: Option<u32>,
    sig: Arc<AtomicUsize>,
    mut tick: impl FnMut() -> Result<()>,
) -> Result<i32> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(code(status));
        }
        let received = sig.load(Ordering::Relaxed);
        if received != 0 || timeout.is_some_and(|n| start.elapsed().as_secs() >= u64::from(n)) {
            // bwrap --die-with-parent and the PID namespace take its descendants with it.
            let _ = child.kill();
            child.wait()?;
            if received != 0 {
                return Ok(128 + received as i32);
            }
            eprintln!("hpcbox: session timed out");
            return Ok(124);
        }
        tick()?;
        thread::sleep(Duration::from_millis(50));
    }
}

fn limit(resource: libc::__rlimit_resource_t, value: Option<u32>, scale: u64) -> Result<()> {
    if let Some(n) = value {
        let requested = u64::from(n) * scale;
        let mut l = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: the pointers refer to an initialized rlimit struct for the duration of each call.
        if unsafe { libc::getrlimit(resource, &mut l) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        l.rlim_cur = l.rlim_cur.min(requested);
        l.rlim_max = l.rlim_cur;
        if unsafe { libc::setrlimit(resource, &l) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

/// Called inside the new namespaces. No privileged host operations here.
pub fn enter(argv: Vec<String>) -> Result<i32> {
    let init: Init = state::read_json(Path::new("/box/init.json"))?;
    let l = init.limits;
    limit(libc::RLIMIT_CORE, Some(0), 1)?;
    limit(libc::RLIMIT_AS, l.address_space_mb, 1024 * 1024)?;
    limit(libc::RLIMIT_CPU, l.cpu_secs, 1)?;
    limit(libc::RLIMIT_FSIZE, l.file_size_mb, 1024 * 1024)?;
    limit(libc::RLIMIT_NOFILE, l.open_files, 1)?;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    if init.ports.is_empty() {
        let err = cmd.exec();
        bail!("could not execute {} in sandbox: {err}", argv[0]);
    }
    let _relay = api::relay(init.ports)?;
    Ok(code(cmd.status().context("starting sandbox command")?))
}
