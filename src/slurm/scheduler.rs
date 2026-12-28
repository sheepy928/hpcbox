use super::{Resources, Slurm};
use crate::state::uid;
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Write},
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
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

/// The outcome of sbatch. An error instead means that a job may or may not exist.
#[derive(Debug, PartialEq, Eq)]
pub enum Submission {
    Accepted(u64),
    /// Nothing was queued. The reason is safe to show to the guest.
    Refused {
        reason: String,
        /// slurmctld itself said no. It may keep a record of the job as FAILED.
        by_slurm: bool,
    },
}

/// A scheduler command.
struct Running {
    exe: String,
    child: Child,
    start: Instant,
}

/// What a command has printed so far. This comes through a pipe, not a file: a full disk
/// cannot swallow an answer, and a wrapper that opens /dev/stderr again cannot erase one.
struct Output {
    pipe: File,
    text: Vec<u8>,
}

const MAX_OUTPUT: usize = 1 << 20;

impl Output {
    fn new(pipe: Option<impl Into<OwnedFd>>) -> Result<Self> {
        let pipe = File::from(pipe.context("missing pipe")?.into());
        // SAFETY: the descriptor is open, and this only affects our end of the pipe.
        let done = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        ensure!(done == 0, "pipe: {}", io::Error::last_os_error());
        Ok(Self { pipe, text: vec![] })
    }

    /// Read without waiting. Returns whether there was anything to read.
    fn read(&mut self) -> Result<bool> {
        let mut buf = [0; 65536];
        let n = match self.pipe.read(&mut buf) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            n => n?,
        };
        if self.text.len() <= MAX_OUTPUT {
            self.text.extend(&buf[..n]);
        }
        Ok(n > 0)
    }

    /// A site's own messages need not be UTF-8.
    fn finish(self) -> Result<String> {
        ensure!(
            self.text.len() <= MAX_OUTPUT,
            "oversized scheduler response"
        );
        Ok(String::from_utf8_lossy(&self.text).into_owned())
    }
}

/// Diagnostics stay on the trusted side. Never return cluster messages to the guest.
/// Ignore a closed stderr. A panic here would end the broker for the whole session.
fn report(text: &str) {
    let _ = writeln!(io::stderr(), "hpcbox: {text}");
}

/// The refusal in the output of a failed sbatch, or None if a job may still exist.
fn refusal(status: ExitStatus, stderr: &str) -> Option<Submission> {
    const FAILED: &str = "Batch job submission failed: ";
    // Slurm's communication errors. The controller may still have received the job.
    const LOST: [&str; 17] = [
        "timed out",
        "contact slurm",
        "communication",
        "connection",
        "message",
        "zero bytes",
        "header lengths",
        "standby",
        "protocol",
        "incompatible",
        "stream version",
        "authentication",
        "internal error",
        "broken pipe",
        "network",
        "route to host",
        "interrupted",
    ];
    const HOST: &str = "the operator can see why in hpcbox's output on the host";
    let mut lines = stderr.lines().rev();
    let Some((_, reason)) = lines.find_map(|line| line.split_once(FAILED)) else {
        // sbatch prints FAILED for every error from the moment it contacts slurmctld.
        // Without it, its options or the site's own filter ended sbatch before that,
        // with status 1 and a text. Any other end, such as a lost connection of a
        // wrapper or a time limit, says nothing about the job.
        let stopped = status.code() == Some(1) && !stderr.trim().is_empty();
        return stopped.then(|| Submission::Refused {
            reason: format!("it was stopped before submission, {HOST}"),
            by_slurm: false,
        });
    };
    let lower = reason.to_ascii_lowercase();
    if LOST.iter().any(|text| lower.contains(text)) {
        return None;
    }
    // A fixed text of Slurm's, not a message of the site.
    let printable = reason.trim().chars().filter(|c| !c.is_control());
    let mut reason: String = printable.take(200).collect();
    if reason == "Unspecified error" {
        // This is all that Slurm adds when a site's submission plugin says no.
        reason = format!("{reason}, {HOST}");
    }
    Some(Submission::Refused {
        reason,
        by_slurm: true,
    })
}

/// How a command failed that ended by itself.
struct Failure {
    status: ExitStatus,
    stderr: String,
}

impl Running {
    /// Limit time and captured output. The outer error leaves the effect unknown.
    fn finish(mut self) -> Result<std::result::Result<String, Failure>> {
        let exe = &self.exe;
        let mut stdout = Output::new(self.child.stdout.take())?;
        let mut stderr = Output::new(self.child.stderr.take())?;
        loop {
            // In this order, so that nothing an ended command has written is missed.
            let status = self.child.try_wait()?;
            let more = stdout.read()? | stderr.read()?;
            match status {
                Some(status) if !more && status.success() => return Ok(Ok(stdout.finish()?)),
                Some(status) if !more => {
                    let stderr = stderr.finish();
                    let text = stderr.as_deref().unwrap_or("oversized error output");
                    let text = text.chars().take(1000).collect::<String>();
                    report(&format!("{exe} failed ({status}): {text:?}"));
                    let stderr = stderr?;
                    return Ok(Err(Failure { status, stderr }));
                }
                _ if self.start.elapsed() >= Duration::from_secs(20) => {
                    let _ = self.child.kill();
                    self.child.wait()?;
                    bail!("{exe} timed out");
                }
                _ if more => {}
                _ => thread::sleep(Duration::from_millis(25)),
            }
        }
    }
}

impl Slurm {
    /// The command always runs in protected storage. Do not inherit agent secrets,
    /// SBATCH_* overrides or the dashboard's Slurm allocation.
    fn start(&self, dir: &Path, exe: &str, args: &[String]) -> Result<Running> {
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
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for k in ["HOME", "USER", "LOGNAME", "SLURM_CONF"] {
            if let Some(v) = env::var_os(k) {
                cmd.env(k, v);
            }
        }
        let child = cmd
            .spawn()
            .with_context(|| format!("could not start {exe}"))?;
        Ok(Running {
            exe: exe.to_owned(),
            child,
            start: Instant::now(),
        })
    }

    fn call(&self, dir: &Path, exe: &str, args: &[String]) -> Result<String> {
        self.start(dir, exe, args)?
            .finish()?
            .map_err(|_| anyhow!("{exe} failed"))
    }

    pub fn submit(&self, dir: &Path, name: &str, r: &Resources) -> Result<Submission> {
        let sbatch = self
            .launcher(dir, name, r)
            .and_then(|args| self.start(dir, "sbatch", &args));
        let sbatch = match sbatch {
            Ok(running) => running,
            Err(e) => {
                report(&format!("{e:#}"));
                return Ok(Submission::Refused {
                    reason: "sbatch could not be started".into(),
                    by_slurm: false,
                });
            }
        };
        match sbatch.finish()? {
            Ok(output) => Ok(Submission::Accepted(parse_id(&output)?)),
            Err(failure) => refusal(failure.status, &failure.stderr)
                .context("sbatch failed without a clear answer"),
        }
    }

    fn launcher(&self, dir: &Path, name: &str, r: &Resources) -> Result<Vec<String>> {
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
        Ok(args)
    }

    pub fn queue(&self, dir: &Path, names: &[String]) -> Result<Vec<Observation>> {
        let text = self.call(
            dir,
            "squeue",
            &[
                "-a".into(),
                "-t".into(),
                "all".into(),
                format!("--user={}", uid()),
                format!("--name={}", names.join(",")),
                "--format=%i|%j|%T".into(),
            ],
        )?;
        // Only the header proves that the answer is complete enough to rule out a job.
        // A wrapper that adds -M CLUSTER puts a line with that name before it.
        let rows = match text.split_once('\n') {
            Some((line, rest)) if line.starts_with("CLUSTER: ") => rest,
            _ => &text,
        };
        let rows = rows.strip_prefix("JOBID|NAME|STATE\n");
        parse_rows(rows.context("incomplete squeue output")?, false)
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
    use std::os::unix::process::ExitStatusExt;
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

    #[test]
    fn only_a_clear_refusal_frees_a_ticket() {
        let code = |n: i32| ExitStatus::from_raw(n << 8);
        let failed = |why: &str| {
            let line = format!("sbatch: error: Batch job submission failed: {why}\n");
            refusal(code(1), &format!("[SITE] note\n{line}"))
        };
        for why in [
            "Requested node configuration is not available",
            "Invalid account or account/partition combination specified",
            "Job violates accounting/QOS policy (job submit limit, user's size and/or time limits)",
            "Requested time limit is invalid (missing or exceeds some limit)",
            "Memory specification can not be satisfied",
        ] {
            let expected = Submission::Refused {
                reason: why.into(),
                by_slurm: true,
            };
            assert_eq!(failed(why), Some(expected));
        }
        assert!(format!("{:?}", failed("Unspecified error")).contains("the operator can see"));
        for why in [
            "Socket timed out on send/recv operation",
            "Unable to contact slurm controller (connect failure)",
            "Zero Bytes were transmitted or received",
            "Message receive failure",
            "Communication connection failure",
            "Slurm backup controller in standby mode",
            "Protocol authentication error",
            "Connection reset by peer",
        ] {
            assert_eq!(failed(why), None, "{why}");
        }
        // Ended by the site's client filter. Its text names accounts and stays on the host.
        let filter = "[SITE] Account 'x' is not available for user 'someone'.\n";
        match refusal(code(1), filter) {
            Some(Submission::Refused { reason, by_slurm }) => {
                assert!(reason.contains("before submission") && !reason.contains("someone"));
                assert!(!by_slurm);
            }
            other => panic!("{other:?}"),
        }
        // Silence, a signal, timeout, ssh or a shell's 128 + signal prove nothing.
        assert_eq!(refusal(code(1), " \n"), None);
        for status in [ExitStatus::from_raw(9), code(124), code(137), code(255)] {
            assert_eq!(refusal(status, filter), None, "{status}");
        }
    }
}
