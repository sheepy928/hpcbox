mod ledger;
mod scheduler;
mod step;
mod transport;

use crate::config::{disjoint, Network, View};
use anyhow::{ensure, Context, Result};
use clap::Args;
pub use ledger::{confirm_rejection, worker};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};
pub use transport::{client, listen};

/// No profile means no scheduler access. All authority comes from the trusted
/// policy, never from the request or from a payload's interpreter/directives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Slurm {
    bin_dir: PathBuf,
    partition: Option<String>,
    gpu_partition: Option<String>,
    account: Option<String>,
    qos: Option<String>,
    comment: Option<String>,
    max_nodes: u32,
    max_cpus: u32,
    max_mem_mb: u32,
    max_minutes: u32,
    max_gpus: u32,
    max_active: u32,
    max_jobs: u32,
    max_per_minute: u32,
    gpu_minutes: Option<u64>,
    job_network: Network,
    allowed_argv: Option<Vec<String>>,
    api: Vec<crate::api::Endpoint>,
}

impl Default for Slurm {
    fn default() -> Self {
        Self {
            bin_dir: "/usr/bin".into(),
            partition: None,
            gpu_partition: None,
            account: None,
            qos: None,
            comment: None,
            max_nodes: 1,
            max_cpus: 4,
            max_mem_mb: 8192,
            max_minutes: 60,
            max_gpus: 0,
            max_active: 1,
            max_jobs: 10,
            max_per_minute: 4,
            gpu_minutes: None,
            job_network: Network::None,
            allowed_argv: None,
            api: Vec::new(),
        }
    }
}

impl Slurm {
    pub fn host_network(&self) -> bool {
        self.job_network == Network::Host
    }
    pub fn validate(&mut self, view: &View, state: &Path) -> Result<()> {
        validate_job_apis(&self.api, view, Some(state), self.job_network)?;
        ensure!(self.bin_dir.is_absolute(), "slurm.bin_dir must be absolute");
        self.bin_dir = self
            .bin_dir
            .canonicalize()
            .context("Slurm bin directory missing")?;
        ensure!(
            self.bin_dir.is_dir()
                && disjoint(&self.bin_dir, state)
                && view
                    .all()
                    .filter(|m| m.writable)
                    .all(|m| disjoint(&m.source, &self.bin_dir)),
            "Slurm bin directory must be separate from state and writable mounts"
        );
        std::env::join_paths([&self.bin_dir]).context("invalid Slurm bin directory for PATH")?;
        let step = (self.max_nodes > 1).then_some("srun");
        for exe in ["sbatch", "squeue", "sacct", "scancel"]
            .into_iter()
            .chain(step)
        {
            let p = self
                .bin_dir
                .join(exe)
                .canonicalize()
                .with_context(|| format!("missing {exe} in {}", self.bin_dir.display()))?;
            ensure!(
                p.is_file()
                    && disjoint(&p, state)
                    && view
                        .all()
                        .filter(|m| m.writable)
                        .all(|m| disjoint(&m.source, &p)),
                "cannot use a scheduler binary from a writable mount or the state directory"
            );
        }
        ensure!(
            [
                &self.partition,
                &self.gpu_partition,
                &self.account,
                &self.qos,
                &self.comment
            ]
            .into_iter()
            .flatten()
            .all(|v| !v.is_empty()
                && v.len() <= 128
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))),
            "invalid partition, account, qos or comment"
        );
        ensure!(
            state.to_str().is_some_and(|s| s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))),
            "Slurm state path must use only letters, digits and /._-"
        );
        ensure!(
            (1..=1024).contains(&self.max_nodes)
                && self.max_cpus > 0
                && self.max_mem_mb > 0
                && self.max_minutes > 0
                && self.max_minutes <= 525600
                && self.max_gpus <= 1024
                && (1..=128).contains(&self.max_active)
                && (1..=1000).contains(&self.max_jobs)
                && self.max_per_minute > 0
                && self.gpu_minutes.is_none_or(|m| m <= u64::MAX / 60),
            "invalid Slurm limits"
        );
        if let Some(argv) = &self.allowed_argv {
            Payload::Argv(argv.clone())
                .validate()
                .context("invalid allowed_argv")?;
            ensure!(
                Path::new(&argv[0]).is_absolute(),
                "allowed_argv needs an absolute executable path"
            );
        }
        Ok(())
    }
}

fn validate_job_apis(
    apis: &[crate::api::Endpoint],
    view: &View,
    state: Option<&Path>,
    network: Network,
) -> Result<()> {
    let mut ports = std::collections::BTreeSet::new();
    for ep in apis {
        ensure!(
            network == Network::None,
            "the worker model proxy requires a private network"
        );
        ensure!(ports.insert(ep.port), "duplicate worker API port");
        ep.validate(view, state, true)?;
    }
    Ok(())
}

#[derive(Clone, Debug, Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    /// Number of nodes. Each runs one sandbox. Job totals must divide evenly.
    #[arg(long, default_value_t = 1)]
    #[serde(default = "one_node")]
    nodes: u32,
    /// Total CPUs across all nodes.
    #[arg(long, default_value_t = 1)]
    cpus: u32,
    /// Total memory in MiB across all nodes.
    #[arg(long, default_value_t = 1024)]
    mem_mb: u32,
    /// Requested wall time in whole minutes.
    #[arg(long, default_value_t = 10)]
    minutes: u32,
    /// Total NVIDIA GPUs across all nodes.
    #[arg(long, default_value_t = 0)]
    gpus: u32,
}

fn one_node() -> u32 {
    1
}

impl Resources {
    fn check_layout(&self) -> Result<()> {
        ensure!(
            (1..=1024).contains(&self.nodes)
                && self.cpus >= self.nodes
                && self.mem_mb >= self.nodes
                && self.cpus % self.nodes == 0
                && self.mem_mb % self.nodes == 0
                && self.gpus % self.nodes == 0,
            "job CPU, memory and GPU totals must divide evenly across nodes, with CPU and memory on every node"
        );
        Ok(())
    }
}

#[derive(Debug, Args)]
pub struct Submit {
    #[command(flatten)]
    resources: Resources,
    /// Snapshot a Bash script inside the sandbox. Slurm directives are ignored.
    #[arg(long, conflicts_with = "command")]
    script: Option<PathBuf>,
    /// Exact guest argv, without a host shell.
    #[arg(last=true,required_unless_present="script",num_args=1..)]
    command: Vec<String>,
}

const MAX_SCRIPT: usize = 128 * 1024;

impl Submit {
    pub fn request(self) -> Result<Request> {
        let payload = match self.script {
            Some(path) => {
                let mut s = String::new();
                fs::File::open(path)?
                    .take(MAX_SCRIPT as u64 + 1)
                    .read_to_string(&mut s)?;
                Payload::Script(s)
            }
            None => Payload::Argv(self.command),
        };
        payload.validate()?;
        Ok(Request::Submit {
            resources: self.resources,
            payload,
        })
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Submit {
        resources: Resources,
        payload: Payload,
    },
    Jobs,
    Status {
        ticket: u32,
    },
    Cancel {
        ticket: u32,
    },
    Logs {
        ticket: u32,
        stderr: bool,
        bytes: u32,
    },
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Payload {
    Script(String),
    Argv(Vec<String>),
}

impl Payload {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Script(s) => ensure!(
                !s.is_empty() && s.len() <= MAX_SCRIPT && !s.contains('\0'),
                "script must be 1..128 KiB of UTF-8 without NUL"
            ),
            Self::Argv(a) => ensure!(
                !a.is_empty()
                    && !a[0].is_empty()
                    && a.len() <= 1024
                    && a.iter().all(|v| v.len() < MAX_SCRIPT && !v.contains('\0')),
                "invalid job command"
            ),
        }
        Ok(())
    }
}
