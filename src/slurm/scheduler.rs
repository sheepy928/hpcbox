use super::{Resources, Slurm};
use crate::state::uid;
use anyhow::{bail, ensure, Context, Result};
use std::{
    env,
    fs::{self, File},
    io::{Read, Seek},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub struct Observation {
    pub id: u64,
    pub name: String,
    pub state: String,
    pub seconds: Option<u64>,
    pub exit_code: Option<String>,
}

fn capture(mut f: File) -> Result<String> {
    f.rewind()?;
    let mut out = String::new();
    f.take(1_048_577).read_to_string(&mut out)?;
    ensure!(out.len() <= 1_048_576, "oversized scheduler response");
    Ok(out)
}

impl Slurm {
    /// Limit time and captured output. The command always runs in protected storage.
    /// Do not inherit agent secrets, SBATCH_* overrides or the dashboard's Slurm allocation.
    fn call(&self, dir: &Path, exe: &str, args: &[String]) -> Result<String> {
        let stdout = tempfile::tempfile_in("/tmp")?;
        let stderr = tempfile::tempfile_in("/tmp")?;
        // Skipjack's site plugin calls sacctmgr and scontrol by name. Give it
        // the configured Slurm installation, never the caller's ambient PATH.
        let path = env::join_paths([
            self.bin_dir.as_path(),
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ])?;
        let mut cmd = Command::new(self.bin_dir.join(exe));
        cmd.args(args)
            .current_dir(dir)
            .env_clear()
            .env("PATH", path)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        for k in ["HOME", "USER", "LOGNAME", "SLURM_CONF"] {
            if let Some(v) = env::var_os(k) {
                cmd.env(k, v);
            }
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("could not start {exe}"))?;
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                if status.success() {
                    return capture(stdout);
                }
                let reason = capture(stderr).unwrap_or_default();
                // Diagnostic stays on the trusted side. Never return cluster messages to the guest.
                eprintln!(
                    "hpcbox: {exe} failed ({status}): {:?}",
                    reason.chars().take(1000).collect::<String>()
                );
                bail!("{exe} failed");
            }
            if start.elapsed() >= Duration::from_secs(20) {
                let _ = child.kill();
                child.wait()?;
                bail!("{exe} timed out");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn submit(&self, dir: &Path, name: &str, r: &Resources) -> Result<u64> {
        r.check_layout()?;
        // No data from the payload is interpolated into this script. The state
        // path is restricted to shell- and Slurm-safe components in validate().
        let worker = dir.parent().context("job directory")?.join("worker");
        let wrapper = dir.join("launch.sh");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexec {} __worker {}\n",
                worker.display(),
                dir.display()
            ),
        )?;
        let mut args = vec![
            "--parsable".into(),
            format!("--nodes={}", r.nodes),
            format!("--ntasks={}", r.nodes),
            "--export=NIL".into(),
            "--no-requeue".into(),
            format!("--job-name={name}"),
            format!("--cpus-per-task={}", r.cpus / r.nodes),
            format!("--mem={}M", r.mem_mb / r.nodes),
            format!("--time={}", r.minutes),
            format!("--chdir={}", dir.display()),
            format!("--output={}/stdout", dir.display()),
            format!("--error={}/stderr", dir.display()),
        ];
        if r.nodes > 1 {
            args.push("--ntasks-per-node=1".into());
        }
        let part = if r.gpus > 0 {
            args.push(format!("--gres=gpu:{}", r.gpus / r.nodes));
            self.gpu_partition.as_ref().or(self.partition.as_ref())
        } else {
            self.partition.as_ref()
        };
        for (name, value) in [
            ("partition", part),
            ("account", self.account.as_ref()),
            ("qos", self.qos.as_ref()),
            ("comment", self.comment.as_ref()),
        ] {
            if let Some(v) = value {
                args.push(format!("--{name}={v}"));
            }
        }
        args.push(wrapper.to_string_lossy().into_owned());
        let output = self.call(dir, "sbatch", &args)?;
        parse_id(&output)
    }

    pub fn queue(&self, dir: &Path, names: &[String]) -> Result<Vec<Observation>> {
        let text = self.call(
            dir,
            "squeue",
            &[
                "-h".into(),
                "-a".into(),
                "-t".into(),
                "all".into(),
                format!("--user={}", uid()),
                format!("--name={}", names.join(",")),
                "--format=%i|%j|%T".into(),
            ],
        )?;
        parse_rows(&text, false)
    }

    pub fn accounting(&self, dir: &Path, ids: &[String]) -> Result<Vec<Observation>> {
        ensure!(!ids.is_empty(), "no jobs specified");
        let text = self.call(
            dir,
            "sacct",
            &[
                "-n".into(),
                "-P".into(),
                "-X".into(),
                format!("--user={}", uid()),
                format!("--jobs={}", ids.join(",")),
                "--format=JobIDRaw,JobName%64,State%64,ElapsedRaw,ExitCode".into(),
            ],
        )?;
        parse_rows(&text, true)
    }

    /// A submission whose response was lost may already have left the queue.
    pub fn by_name(&self, dir: &Path, names: &[String], since: u64) -> Result<Vec<Observation>> {
        ensure!(!names.is_empty(), "no job names specified");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let lookback = now.saturating_sub(since).saturating_add(300).min(7 * 86400);
        let text = self.call(
            dir,
            "sacct",
            &[
                "-n".into(),
                "-P".into(),
                "-X".into(),
                format!("--user={}", uid()),
                format!("--starttime=now-{lookback}seconds"),
                format!("--name={}", names.join(",")),
                "--format=JobIDRaw,JobName%64,State%64,ElapsedRaw,ExitCode".into(),
            ],
        )?;
        parse_rows(&text, true)
    }

    pub fn cancel(&self, dir: &Path, name: &str, id: u64) -> Result<()> {
        // Also constrain the scheduler-side action by the unguessable job name.
        self.call(dir, "scancel", &[format!("--name={name}"), id.to_string()])?;
        Ok(())
    }
}

fn parse_id(s: &str) -> Result<u64> {
    let s = s.trim();
    ensure!(s.lines().count() == 1, "expected one Slurm job id");
    let id = s.split_once(';').map_or(s, |(id, _)| id);
    ensure!(id.bytes().all(|b| b.is_ascii_digit()), "invalid job id");
    let n = id.parse()?;
    ensure!(n > 0, "zero job id");
    Ok(n)
}

fn parse_rows(text: &str, accounting: bool) -> Result<Vec<Observation>> {
    text.lines()
        .filter(|s| !s.trim().is_empty())
        .map(|line| {
            let fields = line.split('|').map(str::trim).collect::<Vec<_>>();
            ensure!(
                fields.len() == if accounting { 5 } else { 3 },
                "unexpected scheduler output"
            );
            let state = fields[2]
                .split_whitespace()
                .next()
                .context("missing job state")?
                .trim_end_matches('+');
            ensure!(
                state.bytes().all(|c| c.is_ascii_uppercase() || c == b'_'),
                "invalid job state"
            );
            Ok(Observation {
                id: parse_id(fields[0])?,
                name: fields[1].to_owned(),
                state: state.to_owned(),
                seconds: fields.get(3).and_then(|s| s.parse().ok()),
                exit_code: fields.get(4).map(|s| s.to_string()),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parsable_output() {
        assert_eq!(parse_id("123;cluster\n").unwrap(), 123);
        assert_eq!(parse_id(" 567\n").unwrap(), 567);
        for text in ["0", "Submitted batch job 1", "1;site\n2", "1_2", ""] {
            assert!(parse_id(text).is_err());
        }
        let row = parse_rows("123|tag|CANCELLED by 7|31|0:15\n", true)
            .unwrap()
            .remove(0);
        assert_eq!(row.seconds, Some(31));
        assert_eq!(row.state, "CANCELLED");
        assert!(parse_rows("123|tag|", false).is_err());
    }
}
