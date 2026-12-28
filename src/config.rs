use crate::{api::Endpoint, slurm::Slurm};
use anyhow::{ensure, Context, Result};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Component, Path, PathBuf},
};

#[derive(Args, Debug, Default)]
pub struct Options {
    /// Trusted TOML policy. Repeat to combine independent profiles. No auto-discovery.
    #[arg(short, long)]
    pub config: Vec<PathBuf>,
    /// Host directory to share as /work. Required here or in the policy.
    #[arg(short, long)]
    pub workspace: Option<PathBuf>,
    /// Mount the workspace read-only.
    #[arg(long)]
    pub read_only: bool,
    /// Additional, disjoint read-only mount. Repeat as needed.
    #[arg(long, value_name = "HOST=GUEST")]
    pub ro: Vec<String>,
    /// Additional, disjoint writable mount. Repeat as needed.
    #[arg(long, value_name = "HOST=GUEST")]
    pub rw: Vec<String>,
    /// Mount one trusted executable read-only at /tools/<filename>.
    #[arg(long, value_name = "FILE")]
    pub tool: Vec<PathBuf>,
    /// Expose a named host variable to the agent (including its contents).
    #[arg(long, value_name = "NAME")]
    pub env: Vec<String>,
    /// Set a literal agent variable. Use --env for sensitive values.
    #[arg(long, value_name = "NAME=VALUE")]
    pub set: Vec<String>,
    /// Host shares the host's network, including loopback. Default is none.
    #[arg(long)]
    pub network: Option<Network>,
    /// Stop the session after this many seconds.
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<u32>,
    /// Expose NVIDIA devices from the current Slurm allocation.
    #[arg(long)]
    pub gpu: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    #[default]
    None,
    Host,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub timeout_secs: Option<u32>,
    pub cpu_secs: Option<u32>,
    pub address_space_mb: Option<u32>,
    pub file_size_mb: Option<u32>,
    pub open_files: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub source: PathBuf,
    pub target: PathBuf,
    #[serde(default)]
    pub writable: bool,
    #[serde(default)]
    pub agent_only: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileConfig {
    entrypoint: Vec<String>,
    workspace: Option<PathBuf>,
    workspace_target: Option<PathBuf>,
    read_only: bool,
    state: Option<PathBuf>,
    network: Network,
    gpu: bool,
    mounts: Vec<Mount>,
    env: BTreeMap<String, String>,
    job_env: Vec<String>,
    inherit: Vec<String>,
    path_prepend: Vec<PathBuf>,
    limits: Limits,
    slurm: Option<Slurm>,
    api: Vec<Endpoint>,
}

/// Resolve each file's host paths before combining policies. Never let the
/// order of profiles silently override a resource ceiling or network policy.
fn load_files(configs: &[PathBuf]) -> Result<FileConfig> {
    use toml::{Table, Value};
    fn absolute(value: &mut Value, base: &Path) -> Result<()> {
        let s = value.as_str().context("host paths must be strings")?;
        ensure!(!s.is_empty(), "empty host path");
        *value = Value::String(
            base.join(s)
                .to_str()
                .context("expected a UTF-8 path")?
                .to_owned(),
        );
        Ok(())
    }
    let mut combined = Table::new();
    for p in configs {
        let base = p.parent().context("missing policy directory")?;
        let mut table: Table = toml::from_str(&fs::read_to_string(p)?)
            .with_context(|| format!("reading {}", p.display()))?;
        for key in ["workspace", "state"] {
            if let Some(v) = table.get_mut(key) {
                absolute(v, base)?;
            }
        }
        if let Some(Value::Array(mounts)) = table.get_mut("mounts") {
            for m in mounts {
                if let Some(v) = m.get_mut("source") {
                    absolute(v, base)?;
                }
            }
        }
        for (key, value) in table {
            let Some(old) = combined.get_mut(&key) else {
                combined.insert(key, value);
                continue;
            };
            match (key.as_str(), old, value) {
                (
                    "mounts" | "api" | "inherit" | "job_env" | "path_prepend",
                    Value::Array(a),
                    Value::Array(b),
                ) => a.extend(b),
                ("env", Value::Table(a), Value::Table(b)) => {
                    for (k, v) in b {
                        ensure!(
                            a.insert(k.clone(), v).is_none(),
                            "duplicate policy setting env.{k}"
                        );
                    }
                }
                _ => anyhow::bail!("duplicate policy setting {key}"),
            }
        }
    }
    Ok(Value::Table(combined).try_into()?)
}

/// These are the only pieces of the agent's filesystem policy shared with workers.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct View {
    pub workspace: Mount,
    pub mounts: Vec<Mount>,
    pub path_prepend: Vec<PathBuf>,
}

pub struct Policy {
    pub entrypoint: Vec<String>,
    pub view: View,
    pub state: Option<PathBuf>,
    pub limits: Limits,
    pub network: Network,
    pub gpu: bool,
    pub env: BTreeMap<String, String>,
    /// The part of env that batch jobs get as well.
    pub job_env: BTreeMap<String, String>,
    pub slurm: Option<Slurm>,
    pub api: Vec<Endpoint>,
}

pub fn disjoint(a: &Path, b: &Path) -> bool {
    !a.starts_with(b) && !b.starts_with(a)
}

fn clean_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && path
            .to_str()
            .is_some_and(|p| !p.chars().any(char::is_control))
}

/// Resolve existing ancestors without creating anything for 'plan'.
fn state_path(p: &Path) -> Result<PathBuf> {
    ensure!(p.is_absolute(), "state path must be absolute");
    if p.try_exists()? {
        ensure!(!p.is_symlink(), "state cannot be a symbolic link");
        let path = p.canonicalize()?;
        ensure!(clean_absolute(&path), "invalid state path");
        return Ok(path);
    }
    let parent = p.parent().context("invalid state path")?;
    let path = state_path(parent)?.join(p.file_name().context("invalid state directory name")?);
    ensure!(clean_absolute(&path), "invalid state path");
    Ok(path)
}

fn check_target(p: &Path) -> Result<()> {
    ensure!(clean_absolute(p), "invalid guest path {}", p.display());
    let top = p.components().nth(1).context("cannot mount over /")?;
    let reserved = [
        "box", "bin", "sbin", "lib", "lib32", "lib64", "usr", "etc", "dev", "proc", "sys", "run",
        "home", "root", "tmp", "var",
    ];
    ensure!(
        !reserved.iter().any(|name| top.as_os_str() == *name),
        "reserved guest path {}",
        p.display()
    );
    Ok(())
}

fn parse_bind(s: &str, writable: bool) -> Result<Mount> {
    let (src, dst) = s.split_once('=').context("use HOST=GUEST for a mount")?;
    ensure!(!src.is_empty() && !dst.is_empty(), "empty mount path");
    Ok(Mount {
        source: src.into(),
        target: dst.into(),
        writable,
        agent_only: false,
    })
}

pub fn variable(k: &str) -> Result<()> {
    ensure!(
        !k.is_empty()
            && k.bytes().all(|v| v.is_ascii_alphanumeric() || v == b'_')
            && !k.as_bytes()[0].is_ascii_digit(),
        "invalid environment variable name"
    );
    ensure!(
        !matches!(
            k,
            "PATH" | "HOME" | "USER" | "LOGNAME" | "TMPDIR" | "PWD" | "BASH_ENV" | "ENV"
        ) && !["LD_", "HPCBOX_", "SLURM_", "SBATCH_", "SRUN_"]
            .iter()
            .any(|s| k.starts_with(s)),
        "reserved environment name {k}"
    );
    Ok(())
}

impl View {
    pub fn all(&self) -> impl Iterator<Item = &Mount> {
        std::iter::once(&self.workspace).chain(self.mounts.iter())
    }

    pub fn validate(&self, state: Option<&Path>) -> Result<()> {
        ensure!(
            self.workspace.source.is_dir(),
            "workspace must be a directory"
        );
        let home = env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok());
        for (i, m) in self.all().enumerate() {
            let s = &m.source;
            check_target(&m.target)?;
            ensure!(
                clean_absolute(s)
                    && fs::canonicalize(s).with_context(|| format!("checking {}", s.display()))?
                        == *s,
                "source changed or is not canonical: {}",
                s.display()
            );
            ensure!(
                s.is_file() || s.is_dir(),
                "only regular files and directories may be mounted"
            );
            ensure!(
                s.parent().is_some()
                    && !["/dev", "/proc", "/sys", "/run", "/var/run"]
                        .iter()
                        .any(|root| s.starts_with(root))
                    && !["/tmp", "/var", "/var/tmp", "/etc", "/home"]
                        .iter()
                        .any(|root| s == Path::new(root))
                    && !home.as_ref().is_some_and(|h| h.starts_with(s)),
                "refusing broad or special host mount {}",
                s.display()
            );
            if m.writable {
                ensure!(
                    !s.starts_with("/usr") && !s.starts_with("/etc"),
                    "system files must stay read-only"
                );
            }
            if let Some(state) = state {
                ensure!(
                    disjoint(s, state),
                    "state and the mounted source {} must be disjoint",
                    s.display()
                );
            }
            for old in self.all().take(i) {
                ensure!(
                    disjoint(&old.target, &m.target),
                    "guest mounts overlap: {} and {}",
                    old.target.display(),
                    m.target.display()
                );
                ensure!(
                    disjoint(&old.source, s),
                    "host mounts overlap: {} and {}",
                    old.source.display(),
                    s.display()
                );
            }
        }
        for p in &self.path_prepend {
            ensure!(
                clean_absolute(p) && !p.to_string_lossy().contains(':'),
                "invalid path_prepend entry"
            );
        }
        Ok(())
    }
}

impl Policy {
    pub fn load(opts: Options, state: Option<PathBuf>) -> Result<Self> {
        let cwd = env::current_dir()?;
        let configs = opts
            .config
            .iter()
            .map(|p| {
                p.canonicalize()
                    .with_context(|| format!("locating policy {}", p.display()))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut c = load_files(&configs)?;
        let state = state
            .or(c.state)
            .map(|s| state_path(&cwd.join(s)))
            .transpose()?;
        if let Some(s) = &state {
            ensure!(
                s.parent().is_some()
                    && !s.starts_with("/usr")
                    && !s.starts_with("/etc")
                    && !s.starts_with("/dev")
                    && !s.starts_with("/proc")
                    && !s.starts_with("/sys"),
                "invalid state directory"
            );
            ensure!(
                env::var_os("HOME")
                    .and_then(|h| fs::canonicalize(h).ok())
                    .is_none_or(|h| !h.starts_with(s)),
                "use a dedicated state subdirectory"
            );
        }
        let workspace = opts
            .workspace
            .or(c.workspace)
            .context("specify --workspace DIR or set workspace in a trusted policy")?;
        let workspace = Mount {
            source: workspace
                .canonicalize()
                .with_context(|| format!("workspace {}", workspace.display()))?,
            target: c.workspace_target.unwrap_or_else(|| "/work".into()),
            writable: !(opts.read_only || c.read_only),
            agent_only: false,
        };
        for tool in opts.tool {
            ensure!(tool.is_file(), "--tool must name a regular file");
            let target = Path::new("/tools").join(tool.file_name().context("missing tool name")?);
            c.mounts.push(Mount {
                source: tool,
                target,
                writable: false,
                agent_only: true,
            });
        }
        for (mounts, writable) in [(opts.ro, false), (opts.rw, true)] {
            for entry in mounts {
                c.mounts.push(parse_bind(&entry, writable)?);
            }
        }
        for m in &mut c.mounts {
            m.source = m
                .source
                .canonicalize()
                .with_context(|| format!("mount {}", m.source.display()))?;
        }
        let view = View {
            workspace,
            mounts: c.mounts,
            path_prepend: c.path_prepend,
        };
        view.validate(state.as_deref())?;
        let exe = env::current_exe()?.canonicalize()?;
        for m in view.all().filter(|m| m.writable) {
            ensure!(
                !exe.starts_with(&m.source),
                "the sandbox executable must be outside writable mounts"
            );
            for p in &configs {
                ensure!(
                    !p.starts_with(&m.source),
                    "keep trusted policies outside writable mounts"
                );
            }
        }
        let mut inherited = BTreeSet::new();
        for k in c.inherit.into_iter().chain(opts.env) {
            variable(&k)?;
            inherited.insert(k.clone());
            c.env.insert(
                k.clone(),
                env::var(&k).with_context(|| format!("required variable {k} is unavailable"))?,
            );
        }
        for pair in opts.set {
            let (k, v) = pair.split_once('=').context("use --set NAME=VALUE")?;
            c.env.insert(k.into(), v.into());
        }
        for (k, v) in &c.env {
            variable(k)?;
            ensure!(!v.contains('\0'), "NUL in environment value");
        }
        let mut job_env = BTreeMap::new();
        for k in c.job_env {
            // The state keeps these values in plain text. No host secret belongs there.
            ensure!(
                c.slurm.is_none() || !inherited.contains(&k),
                "job_env cannot pass on {k} from the host environment, use --set {k}=VALUE"
            );
            let v = c.env.get(&k).with_context(|| {
                format!("job_env names {k}, which neither [env] nor --set defines")
            })?;
            job_env.insert(k, v.clone());
        }
        if let Some(t) = opts.timeout {
            c.limits.timeout_secs = Some(t);
        }
        let l = &c.limits;
        ensure!(
            [
                l.timeout_secs,
                l.cpu_secs,
                l.address_space_mb,
                l.file_size_mb,
                l.open_files
            ]
            .into_iter()
            .flatten()
            .all(|n| n > 0),
            "limits must be positive"
        );
        let network = opts.network.unwrap_or(c.network);
        let mut ports = BTreeSet::new();
        for ep in &c.api {
            ensure!(
                network == Network::None,
                "the model proxy requires a private network"
            );
            ensure!(ports.insert(ep.port), "duplicate API port");
            ep.validate(&view, state.as_deref(), false)?;
            if let Some(key) = &ep.key_env {
                ensure!(
                    !inherited.contains(key) && !c.env.contains_key(key),
                    "proxy credential {key} must remain outside the sandbox"
                );
            }
        }
        if let Some(slurm) = &mut c.slurm {
            ensure!(
                state.is_some(),
                "Slurm needs --state on storage shared by all nodes"
            );
            slurm.validate(&view, state.as_deref().unwrap())?;
        }
        ensure!(
            c.entrypoint.iter().all(|v| !v.contains('\0'))
                && c.entrypoint.first().is_none_or(|s| !s.is_empty()),
            "invalid entrypoint"
        );
        Ok(Self {
            entrypoint: c.entrypoint,
            view,
            state,
            limits: c.limits,
            network,
            gpu: opts.gpu || c.gpu,
            env: c.env,
            job_env,
            slurm: c.slurm,
            api: c.api,
        })
    }

    pub fn plan(&self) -> serde_json::Value {
        serde_json::json!({
            "view":self.view,"state":self.state,"network":self.network,"gpu":self.gpu,"limits":self.limits,
            "entrypoint":self.entrypoint.first(),"env_names":self.env.keys().collect::<Vec<_>>(),"job_env_names":self.job_env.keys().collect::<Vec<_>>(),"slurm":self.slurm,"api":self.api
        })
    }
}
