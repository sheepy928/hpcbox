#![cfg(target_os = "linux")]

mod agent;
mod api;
mod config;
mod cswap;
mod login;
mod mcp;
mod sandbox;
mod slurm;
mod state;
mod update;

use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use config::{Options, Policy};
use sandbox::{Sandbox, Sockets};
use slurm::{client, Request};
use state::State;
use std::{
    fs,
    path::PathBuf,
    process::{self, Command},
};

#[derive(Parser)]
#[command(
    name = "hpcbox",
    version,
    about = "Run a command in a private Linux sandbox, optionally with scoped Slurm and API access."
)]
struct Cli {
    /// Private, persistent state directory (mode 0700), outside all mounts.
    #[arg(long, global = true, value_name = "DIR")]
    state: Option<PathBuf>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Check or update this host executable from the latest private Linux release.
    Update(update::Args),
    /// Run an official subscription CLI with a clean profile and isolated workspace tools.
    Agent(agent::Args),
    /// Probe Bubblewrap and actual isolation with a temporary workspace.
    Doctor,
    /// Validate policy and print a plan without executing anything.
    Plan(Options),
    /// Start the sandbox. Separate the guest's argv with --.
    Run {
        #[command(flatten)]
        options: Options,
        /// Guest command and arguments, or arguments appended to a configured entrypoint.
        #[arg(last=true,num_args=1..)]
        command: Vec<String>,
    },
    /// Submit a single sandboxed Slurm batch job (from inside an enabled session).
    Submit(slurm::Submit),
    /// List this run's tickets, including GPU usage and reservations.
    Jobs,
    /// Inspect a run-local ticket (not a Slurm job ID).
    Status { ticket: u32 },
    /// Wait for accounting to confirm completion. Exits 1 on a failed job or 124 on timeout.
    Wait {
        ticket: u32,
        /// Stop waiting after this many seconds. The job continues.
        #[arg(long)]
        timeout: Option<u32>,
        /// Polling interval in seconds.
        #[arg(long,default_value_t=15,value_parser=clap::value_parser!(u32).range(3..))]
        interval: u32,
    },
    /// Read a bounded log tail as JSON.
    Logs {
        ticket: u32,
        #[arg(long)]
        stderr: bool,
        #[arg(long, default_value_t = 16384)]
        bytes: u32,
    },
    /// Request cancellation of a live job belonging to this run.
    Cancel { ticket: u32 },
    /// Host only. Release an unconfirmed reservation after independently verifying rejection.
    ConfirmRejection {
        ticket: u32,
        #[arg(long, required = true)]
        verified_no_job: bool,
    },
    #[command(hide = true, name = "__enter")]
    Enter {
        #[arg(last=true,required=true,num_args=1..)]
        command: Vec<String>,
    },
    #[command(hide = true, name = "__worker")]
    Worker {
        dir: PathBuf,
        #[arg(long)]
        task: bool,
    },
    #[command(hide = true, name = "__connect")]
    Connect,
    #[command(hide = true, name = "__mcp")]
    Mcp,
    #[command(hide = true, name = "__login_status")]
    LoginStatus { client: agent::Client },
}

fn run(mut p: Policy, args: Vec<String>) -> Result<i32> {
    let mut argv = std::mem::take(&mut p.entrypoint);
    argv.extend(args);
    ensure!(
        !argv.is_empty(),
        "specify a command after -- or configure entrypoint"
    );
    if p.network == config::Network::Host || p.slurm.as_ref().is_some_and(|s| s.host_network()) {
        eprintln!("hpcbox: host networking enabled by policy; host services and unrestricted egress may be reachable");
    }
    let session = Session::start(&p)?;
    Sandbox {
        view: &p.view,
        home: &session.state.root.join("home"),
        env: &p.env,
        network: p.network,
        gpus: p.gpu.then_some(0),
        limits: &p.limits,
        sockets: Some(&session.sockets),
        script: None,
    }
    .execute(&argv)
}

struct Session {
    _services: Option<tokio::runtime::Runtime>,
    sockets: Sockets,
    state: State,
}

impl Session {
    fn start(p: &Policy) -> Result<Self> {
        let state = State::open(p.state.as_deref(), true)?;
        p.view.validate(Some(&state.root))?;
        let view_path = state.root.join("view.json");
        if view_path.try_exists()? {
            let old: config::View = state::read_json(&view_path)?;
            ensure!(
                old == p.view,
                "stored state belongs to a different filesystem layout, use a fresh state directory"
            );
        } else {
            state::store_json(&view_path, &p.view)?;
        }
        let sockets = Sockets {
            dir: state::temporary()?,
            ports: p.api.iter().map(|e| e.port).collect(),
            slurm: p.slurm.is_some(),
            mcp: false,
        };
        let _services = if p.api.is_empty() && p.slurm.is_none() {
            None
        } else {
            let rt = api::runtime()?;
            for endpoint in p.api.iter().cloned() {
                api::listen(&rt, sockets.dir.path(), endpoint)?;
            }
            if let Some(slurm) = p.slurm.clone() {
                slurm::listen(
                    &rt,
                    &sockets.dir.path().join("slurm.sock"),
                    &state,
                    slurm,
                    p.view.clone(),
                    p.job_env.clone(),
                )?;
            }
            Some(rt)
        };
        Ok(Self {
            _services,
            sockets,
            state,
        })
    }
}

fn doctor() -> Result<()> {
    let version = Command::new(sandbox::BWRAP)
        .arg("--version")
        .output()
        .context("install bubblewrap at /usr/bin/bwrap")?;
    ensure!(version.status.success(), "Bubblewrap is unavailable");
    println!("{}", String::from_utf8_lossy(&version.stdout).trim());
    let tmp = state::temporary()?;
    let work = tmp.path().join("work");
    fs::create_dir(&work)?;
    let hidden = tmp.path().join("hidden");
    fs::write(&hidden, "private")?;
    let opts = Options {
        workspace: Some(work.clone()),
        ..Default::default()
    };
    let probe = r#"set -eu
test "$PWD" = /work
test "$HOME" = /home/box
test ! -e "$1"
test ! -e /run/munge
test ! -e /run/hpcbox/slurm.sock
test -e /proc/1
test -z "$(grep ':' /proc/net/dev | grep -v 'lo:' || :)"
test -w /tmp && test -w /dev/shm
touch /work/probe "$HOME/probe"
"#;
    let exit = run(
        Policy::load(opts, None)?,
        vec![
            "/bin/sh".into(),
            "-c".into(),
            probe.into(),
            "sh".into(),
            hidden.to_string_lossy().into_owned(),
        ],
    )?;
    ensure!(
        exit == 0 && work.join("probe").exists(),
        "isolation probe failed; check user namespaces and site policy"
    );
    println!("PASS: private home, workspace, /proc, loopback-only network and hidden host files. No Slurm jobs submitted.");
    Ok(())
}

fn execute() -> Result<i32> {
    let cli = Cli::parse();
    let request = match cli.action {
        Action::Update(args) => {
            ensure!(cli.state.is_none(), "update does not use --state");
            update::run(args)?;
            return Ok(0);
        }
        Action::Agent(args) => return agent::run(args, cli.state),
        Action::Connect => {
            agent::connect()?;
            return Ok(0);
        }
        Action::Mcp => {
            mcp::serve()?;
            return Ok(0);
        }
        Action::LoginStatus { client } => {
            agent::check(client)?;
            return Ok(0);
        }
        Action::Doctor => {
            doctor()?;
            return Ok(0);
        }
        Action::Plan(options) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&Policy::load(options, cli.state)?.plan())?
            );
            return Ok(0);
        }
        Action::Run { options, command } => return run(Policy::load(options, cli.state)?, command),
        Action::Enter { command } => return sandbox::enter(command),
        Action::Worker { dir, task } => return slurm::worker(&dir, task),
        Action::Submit(submit) => {
            let reply = submit.run(|request| client(cli.state.as_deref(), request))?;
            println!("{reply}");
            return Ok(0);
        }
        Action::Jobs => Request::Jobs,
        Action::Status { ticket } => Request::Status { ticket },
        Action::Wait {
            ticket,
            timeout,
            interval,
        } => {
            use std::time::{Duration, Instant};
            let start = Instant::now();
            loop {
                let info = client(cli.state.as_deref(), Request::Status { ticket })?;
                let job = &info["job"];
                if job["elapsed_secs"].is_number() {
                    println!("{info}");
                    return Ok(i32::from(
                        job["state"] != "COMPLETED" || job["exit_code"] != "0:0",
                    ));
                }
                let remaining =
                    timeout.map(|n| Duration::from_secs(n.into()).saturating_sub(start.elapsed()));
                if remaining == Some(Duration::ZERO) {
                    println!("{info}");
                    return Ok(124);
                }
                std::thread::sleep(
                    Duration::from_secs(interval.into()).min(remaining.unwrap_or(Duration::MAX)),
                );
            }
        }
        Action::Cancel { ticket } => Request::Cancel { ticket },
        Action::ConfirmRejection {
            ticket,
            verified_no_job,
        } => {
            ensure!(
                verified_no_job && cli.state.is_some(),
                "use --state and --verified-no-job on the host"
            );
            let state = State::open(cli.state.as_deref(), false)?;
            println!("{}", slurm::confirm_rejection(&state, ticket)?);
            return Ok(0);
        }
        Action::Logs {
            ticket,
            stderr,
            bytes,
        } => Request::Logs {
            ticket,
            stderr,
            bytes,
        },
    };
    println!(
        "{}",
        serde_json::to_string(&client(cli.state.as_deref(), request)?)?
    );
    Ok(0)
}

fn main() {
    // SAFETY: set the creation mask and mark inherited non-stdio descriptors
    // close-on-exec before starting threads. Never pass a caller's open sockets.
    unsafe {
        libc::umask(0o077);
        if libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        ) != 0
        {
            eprintln!(
                "hpcbox: cannot secure inherited file descriptors: {}",
                std::io::Error::last_os_error()
            );
            process::exit(125);
        }
    }
    match execute() {
        Ok(code) => process::exit(code),
        Err(e) => {
            eprintln!("hpcbox: {e:#}");
            process::exit(125);
        }
    }
}
