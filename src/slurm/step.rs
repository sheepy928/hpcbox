//! Multi-node allocations use a single trusted srun step. Only the worker
//! snapshot and protected job directory are passed to the Slurm launcher.
use super::Resources;
use crate::state::store_json;
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap,
    env, fs,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

fn number(key: &str) -> Result<u32> {
    env::var(key)
        .with_context(|| format!("missing {key}"))?
        .parse()
        .with_context(|| format!("invalid {key}"))
}

pub(super) fn launch(dir: &Path, srun: &Path, r: &Resources) -> Result<i32> {
    ensure!(
        number("SLURM_JOB_NUM_NODES")? == r.nodes,
        "Slurm node count differs from request"
    );
    let bin = srun.parent().context("missing Slurm bin directory")?;
    let mut cmd = Command::new(srun);
    // sbatch --export=NIL already removed the controller environment. Let
    // srun pass its own step variables to the trusted worker. The worker
    // constructs the payload's environment from an empty map.
    cmd.env(
        "PATH",
        env::join_paths([bin, Path::new("/usr/bin"), Path::new("/bin")])?,
    )
    .arg("--export=ALL")
    .arg("--kill-on-bad-exit=1")
    .arg("--mpi=none")
    .arg("--exact")
    .arg("--ntasks-per-node=1")
    .arg(format!("--nodes={}", r.nodes))
    .arg(format!("--ntasks={}", r.nodes))
    .arg(format!("--cpus-per-task={}", r.cpus / r.nodes));
    if r.gpus > 0 {
        cmd.arg(format!("--gres=gpu:{}", r.gpus / r.nodes));
    }
    // Preserve srun's exit status and signal handling as the batch process.
    let err = cmd
        .arg(env::current_exe()?)
        .args(["__worker", "--task"])
        .arg(dir)
        .exec();
    Err(err).context("starting trusted srun step")
}

pub(super) fn task(
    dir: &Path,
    r: &Resources,
    guest: &mut BTreeMap<String, String>,
) -> Result<PathBuf> {
    let rank = number("SLURM_PROCID")?;
    let node = number("SLURM_NODEID")?;
    let local = number("SLURM_LOCALID")?;
    ensure!(
        number("SLURM_JOB_NUM_NODES")? == r.nodes
            && number("SLURM_NTASKS")? == r.nodes
            && node < r.nodes
            && rank < r.nodes
            && local == 0,
        "expected exactly one Slurm task per requested node"
    );
    for (name, value) in [
        ("RANK", rank),
        ("WORLD_SIZE", r.nodes),
        ("LOCAL_RANK", local),
        ("SLURM_NTASKS", r.nodes),
        ("SLURM_PROCID", rank),
        ("SLURM_LOCALID", local),
        ("SLURM_NODEID", node),
    ] {
        guest.insert(name.into(), value.to_string());
    }
    for key in ["SLURMD_NODENAME", "SLURM_JOB_NODELIST", "SLURM_STEP_ID"] {
        if let Ok(value) = env::var(key) {
            guest.insert(key.into(), value);
        }
    }
    // Store scheduler evidence outside all guest mounts before entering the
    // private UTS namespace, where every process sees the hostname hpcbox.
    let mut receipt = guest.clone();
    receipt.insert(
        "hostname".into(),
        fs::read_to_string("/proc/sys/kernel/hostname")?
            .trim()
            .into(),
    );
    for key in ["SLURM_STEP_GPUS", "SLURM_JOB_GPUS", "CUDA_VISIBLE_DEVICES"] {
        if let Ok(value) = env::var(key) {
            receipt.insert(key.into(), value);
        }
    }
    store_json(&dir.join(format!("task-{rank}.json")), &receipt)?;
    Ok(dir.join(format!("home-{rank}")))
}
