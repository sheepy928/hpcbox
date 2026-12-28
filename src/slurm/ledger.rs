use super::{scheduler::Submission, Payload, Request, Resources, Slurm};
use crate::{
    config::{Limits, View},
    sandbox::{Sandbox, Sockets, SCRIPT},
    state::{private_dir, read_json, store_json, temporary},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Serialize, Deserialize)]
struct Ticket {
    ticket: u32,
    name: String,
    submitted_at: u64,
    resources: Resources,
    slurm_id: Option<u64>,
    state: String,
    exit_code: Option<String>,
    elapsed_secs: Option<u64>,
    cancel_requested: bool,
    /// Why Slurm refused the job. Only set on a REJECTED ticket.
    #[serde(default)]
    reason: Option<String>,
}

fn terminal(state: &str) -> bool {
    matches!(
        state,
        "COMPLETED"
            | "CANCELLED"
            | "FAILED"
            | "OUT_OF_MEMORY"
            | "TIMEOUT"
            | "DEADLINE"
            | "NODE_FAIL"
            | "BOOT_FAIL"
            | "PREEMPTED"
            | "REVOKED"
    )
}

impl Ticket {
    fn active(&self) -> bool {
        self.elapsed_secs.is_none()
    }
    fn charge(&self) -> u64 {
        let secs = self
            .elapsed_secs
            .unwrap_or(u64::from(self.resources.minutes) * 60);
        secs.saturating_mul(self.resources.gpus.into())
    }
}

#[derive(Serialize, Deserialize)]
struct Ledger {
    tag: String,
    policy: Slurm,
    view: View,
    /// Variables the operator chose for all jobs.
    #[serde(default)]
    env: BTreeMap<String, String>,
    tickets: Vec<Ticket>,
}

impl Ledger {
    fn charge(&self) -> u64 {
        self.tickets
            .iter()
            .map(Ticket::charge)
            .fold(0, u64::saturating_add)
    }

    fn admit(&self, r: &Resources, now: u64) -> Result<()> {
        let p = &self.policy;
        ensure!(
            (1..=p.max_nodes).contains(&r.nodes),
            "node request exceeds policy or is zero"
        );
        ensure!(
            (1..=p.max_cpus).contains(&r.cpus),
            "CPU request exceeds policy or is zero"
        );
        ensure!(
            (1..=p.max_mem_mb).contains(&r.mem_mb),
            "memory request exceeds policy or is zero"
        );
        ensure!(
            (1..=p.max_minutes).contains(&r.minutes),
            "time request exceeds policy or is zero"
        );
        r.check_layout()?;
        ensure!(
            self.tickets.len() < p.max_jobs as usize,
            "lifetime submission limit reached"
        );
        let recent = self
            .tickets
            .iter()
            .filter(|j| now.saturating_sub(j.submitted_at) < 60)
            .count();
        ensure!(
            recent < p.max_per_minute as usize,
            "submission rate limit reached"
        );
        let active = self.tickets.iter().filter(|j| j.active());
        ensure!(
            active.clone().count() < p.max_active as usize,
            "active job limit reached"
        );
        let allocated: u64 = active.map(|j| u64::from(j.resources.gpus)).sum();
        ensure!(
            allocated + u64::from(r.gpus) <= u64::from(p.max_gpus),
            "GPU concurrency limit exceeded"
        );
        let secs = u64::from(r.gpus) * u64::from(r.minutes) * 60;
        if let Some(cap) = p.gpu_minutes {
            ensure!(
                secs <= (cap * 60).saturating_sub(self.charge()),
                "GPU-minute budget exhausted or reserved"
            );
        }
        Ok(())
    }

    fn ticket(&self, n: u32) -> Result<&Ticket> {
        self.tickets
            .iter()
            .find(|j| j.ticket == n)
            .context("unknown ticket in this run")
    }

    /// Only a matching terminal accounting record can release a reservation.
    /// A missing queue row or a failed poll never frees resources.
    fn refresh(&mut self, dir: &Path) -> Result<()> {
        let names = self
            .tickets
            .iter()
            .filter(|j| j.active())
            .map(|j| j.name.clone())
            .collect::<Vec<_>>();
        if names.is_empty() {
            return Ok(());
        }
        let rows = self.policy.queue(dir, &names)?;
        let mut ids = vec![];
        for j in self.tickets.iter_mut().filter(|j| j.active()) {
            let mut items = rows
                .iter()
                .filter(|r| r.name == j.name && j.slurm_id.is_none_or(|id| r.id == id));
            if let Some(row) = items.next() {
                ensure!(items.next().is_none(), "ambiguous queue entry");
                j.slurm_id = Some(row.id);
                if !terminal(&row.state) {
                    j.state = row.state.clone();
                    continue;
                }
            }
            if let Some(id) = j.slurm_id {
                j.state = "AWAITING_ACCOUNTING".to_string();
                ids.push(id.to_string());
            }
        }
        let mut rows = if ids.is_empty() {
            Vec::new()
        } else {
            self.policy.accounting(dir, &ids)?
        };
        let lost = self
            .tickets
            .iter()
            .filter(|j| j.active() && j.slurm_id.is_none());
        if let Some(since) = lost.clone().map(|j| j.submitted_at).min() {
            let names = lost.map(|j| j.name.clone()).collect::<Vec<_>>();
            rows.extend(self.policy.by_name(dir, &names, since)?);
        }
        for j in self
            .tickets
            .iter_mut()
            .filter(|j| j.state == "AWAITING_ACCOUNTING" || j.state == "UNCONFIRMED")
        {
            let mut items = rows
                .iter()
                .filter(|r| r.name == j.name && j.slurm_id.is_none_or(|id| id == r.id));
            if let Some(row) = items.next() {
                ensure!(items.next().is_none(), "ambiguous accounting entry");
                j.slurm_id = Some(row.id);
                j.state = "AWAITING_ACCOUNTING".into();
                if terminal(&row.state) && row.seconds.is_some() {
                    j.state = row.state.clone();
                    j.elapsed_secs = row.seconds;
                    j.exit_code = row.exit_code.clone();
                }
            }
        }
        Ok(())
    }
}

/// This operator action is deliberately absent from the guest request protocol.
/// Only a user who independently verified a failed submission may free it.
pub fn confirm_rejection(state: &crate::state::State, n: u32) -> Result<Value> {
    let path = state.root.join("slurm.json");
    let mut book: Ledger = read_json(&path)?;
    ensure!(
        book.ticket(n)?.state == "UNCONFIRMED",
        "ticket is not unconfirmed"
    );
    book.refresh(&state.root)
        .context("cannot verify Slurm state; reservation retained")?;
    store_json(&path, &book)?;
    let job = book
        .tickets
        .iter_mut()
        .find(|j| j.ticket == n)
        .context("unknown ticket")?;
    ensure!(
        job.state == "UNCONFIRMED" && job.slurm_id.is_none(),
        "scheduler found this job; reservation retained or reconciled"
    );
    job.state = "CONFIRMED_REJECTED".to_owned();
    job.elapsed_secs = Some(0);
    store_json(&path, &book)?;
    Ok(json!({"ticket":n,"state":"CONFIRMED_REJECTED"}))
}

pub(super) struct Broker {
    dir: PathBuf,
    next_poll: Option<Instant>,
    poll_failed: bool,
}

impl Broker {
    pub fn open(
        dir: &Path,
        settings: Option<(Slurm, View, BTreeMap<String, String>)>,
    ) -> Result<Self> {
        let path = dir.join("slurm.json");
        if path.try_exists()? {
            let book: Ledger = read_json(&path)?;
            if let Some((policy, view, env)) = &settings {
                ensure!(
                    book.policy == *policy && book.view == *view && book.env == *env,
                    "Slurm policy, job_env or filesystem changed; use a fresh state directory"
                );
            }
        } else {
            let (policy, view, env) = settings.context("no Slurm ledger in this state")?;
            // A ledger that was deleted, or that this node cannot see yet, must not start
            // again at ticket 1. Its directory exists before anything is submitted.
            ensure!(
                !dir.join("1").try_exists()?,
                "the Slurm ledger is missing from this state, check it or use a fresh state directory"
            );
            let mut bytes = [0u8; 8];
            File::open("/dev/urandom")?.read_exact(&mut bytes)?;
            let tag = format!("hb-{:016x}", u64::from_le_bytes(bytes));
            // This snapshot remains available even after a local binary upgrade.
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            std::io::copy(&mut File::open(env::current_exe()?)?, tmp.as_file_mut())?;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o700))?;
            tmp.as_file().sync_all()?;
            tmp.persist(dir.join("worker"))?;
            store_json(
                &path,
                &Ledger {
                    tag,
                    policy,
                    view,
                    env,
                    tickets: vec![],
                },
            )?;
        }
        Ok(Self {
            dir: dir.to_owned(),
            next_poll: None,
            poll_failed: false,
        })
    }

    pub fn handle(&mut self, req: Request) -> Result<Value> {
        let path = self.dir.join("slurm.json");
        let mut book: Ledger = read_json(&path)?;
        if let Request::Logs {
            ticket,
            stderr,
            bytes,
        } = req
        {
            book.ticket(ticket)?;
            ensure!(
                (1..=65536).contains(&bytes),
                "log size must be 1..65536 bytes"
            );
            let file =
                self.dir
                    .join(ticket.to_string())
                    .join(if stderr { "stderr" } else { "stdout" });
            if !file.try_exists()? {
                return Ok(json!({"ticket":ticket,"available":false,"text":""}));
            }
            let mut f = File::open(file)?;
            let len = f.metadata()?.len();
            f.seek(SeekFrom::Start(len.saturating_sub(bytes.into())))?;
            let mut data = vec![];
            f.take(bytes.into()).read_to_end(&mut data)?;
            return Ok(
                json!({"ticket":ticket,"available":true,"text":String::from_utf8_lossy(&data)}),
            );
        }
        if let Request::Status { ticket } | Request::Cancel { ticket } = req {
            book.ticket(ticket)?;
        }
        if self.next_poll.is_none_or(|t| Instant::now() >= t)
            && book.tickets.iter().any(Ticket::active)
        {
            self.poll_failed = book.refresh(&self.dir).is_err();
            self.next_poll = Some(Instant::now() + Duration::from_secs(3));
            store_json(&path, &book)?;
        }
        match req {
            Request::Jobs => Ok(
                json!({"jobs":book.tickets,"gpu_seconds_used_or_reserved":book.charge(),
                "gpu_minutes_limit":book.policy.gpu_minutes,"poll_failed":self.poll_failed}),
            ),
            Request::Status { ticket } => {
                Ok(json!({"job":book.ticket(ticket)?,"poll_failed":self.poll_failed}))
            }
            Request::Cancel { ticket } => {
                let j = book
                    .tickets
                    .iter_mut()
                    .find(|j| j.ticket == ticket)
                    .unwrap();
                ensure!(
                    j.active() && !j.cancel_requested,
                    "already finished or cancellation requested"
                );
                let id = j.slurm_id.context("job id not confirmed")?;
                let live = book
                    .policy
                    .queue(&self.dir, std::slice::from_ref(&j.name))?;
                ensure!(
                    live.iter()
                        .any(|row| row.id == id && row.name == j.name && !terminal(&row.state)),
                    "cannot confirm a live, owned job"
                );
                book.policy.cancel(&self.dir, &j.name, id)?;
                j.cancel_requested = true;
                store_json(&path, &book)?;
                Ok(json!({"ticket":ticket,"cancel_requested":true}))
            }
            Request::Submit {
                mut resources,
                payload,
            } => {
                payload.validate()?;
                book.policy.default_memory(&mut resources);
                if let Some(allowed) = &book.policy.allowed_argv {
                    ensure!(
                        matches!(&payload, Payload::Argv(args) if args == allowed),
                        "only the exact command in slurm.allowed_argv is permitted"
                    );
                }
                let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
                book.admit(&resources, now)?;
                let n = book.tickets.len() as u32 + 1;
                let name = format!("{}-{n}", book.tag);
                let dir = self.dir.join(n.to_string());
                private_dir(&dir)?;
                if resources.nodes == 1 {
                    private_dir(&dir.join("home"))?;
                } else {
                    for rank in 0..resources.nodes {
                        private_dir(&dir.join(format!("home-{rank}")))?;
                    }
                }
                let (argv, script) = match payload {
                    Payload::Argv(argv) => (argv, false),
                    Payload::Script(s) => {
                        fs::write(dir.join("script"), s)?;
                        (vec!["/bin/bash".to_string(), SCRIPT.to_string()], true)
                    }
                };
                let mut view = book.view.clone();
                view.mounts.retain(|m| !m.agent_only);
                store_json(
                    &dir.join("job.json"),
                    &JobSpec {
                        argv,
                        script,
                        resources: resources.clone(),
                        view,
                        env: book.env.clone(),
                        network: book.policy.job_network,
                        srun: (resources.nodes > 1).then(|| book.policy.bin_dir.join("srun")),
                        api: book.policy.api.clone(),
                    },
                )?;
                book.tickets.push(Ticket {
                    ticket: n,
                    name: name.clone(),
                    resources: resources.clone(),
                    submitted_at: now,
                    slurm_id: None,
                    state: "UNCONFIRMED".to_owned(),
                    exit_code: None,
                    elapsed_secs: None,
                    cancel_requested: false,
                    reason: None,
                });
                // Reserve first. A crash, transport error or malformed response must
                // never cause an automatic duplicate submission or a free refund.
                store_json(&path, &book)?;
                let unconfirmed = || {
                    format!("ticket {n}: submission unconfirmed, reservation retained; check jobs before retrying")
                };
                let outcome = book
                    .policy
                    .submit(&dir, &name, &resources)
                    .with_context(unconfirmed)?;
                let (reason, by_slurm) = match outcome {
                    Submission::Accepted(id) => {
                        let ticket = book.tickets.last_mut().unwrap();
                        ticket.slurm_id = Some(id);
                        ticket.state = "SUBMITTED".into();
                        store_json(&path, &book)?;
                        return Ok(
                            json!({"ticket":n,"slurm_id":id,"name":name,"resources":resources}),
                        );
                    }
                    Submission::Refused { reason, by_slurm } => (reason, by_slurm),
                };
                // Free the ticket only if the queue agrees. Any other job of this name
                // was accepted after all, even if it has already ended.
                let rows = book
                    .policy
                    .queue(&self.dir, std::slice::from_ref(&name))
                    .ok()
                    .filter(|rows| rows.iter().all(|row| by_slurm && row.state == "FAILED"))
                    .with_context(unconfirmed)?;
                let ticket = book.tickets.last_mut().unwrap();
                ticket.slurm_id = rows.first().map(|row| row.id);
                ticket.state = "REJECTED".into();
                ticket.elapsed_secs = Some(0);
                ticket.reason = Some(reason.clone());
                store_json(&path, &book)?;
                bail!("ticket {n}: Slurm did not accept this job: {reason}. Nothing was queued and the ticket no longer counts as active.")
            }
            Request::Logs { .. } => unreachable!(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct JobSpec {
    view: View,
    #[serde(default)]
    env: BTreeMap<String, String>,
    resources: Resources,
    script: bool,
    argv: Vec<String>,
    network: crate::config::Network,
    #[serde(default)]
    srun: Option<PathBuf>,
    api: Vec<crate::api::Endpoint>,
}

/// Run by Slurm using the protected worker snapshot. No submission socket,
/// agent home, parent environment or model credentials reach this process's guest.
/// Of the agent's variables it only gets those the operator named in job_env.
pub fn worker(dir: &Path, task: bool) -> Result<i32> {
    let spec: JobSpec = read_json(&dir.join("job.json"))?;
    let resources = &spec.resources;
    resources.check_layout()?;
    if resources.nodes > 1 && !task {
        return super::step::launch(
            dir,
            spec.srun.as_deref().context("missing srun")?,
            resources,
        );
    }
    ensure!(task == (resources.nodes > 1), "invalid worker mode");
    spec.view.validate(dir.parent())?;
    super::validate_job_apis(&spec.api, &spec.view, dir.parent(), spec.network)?;
    let sockets = Sockets {
        dir: temporary()?,
        ports: spec.api.iter().map(|ep| ep.port).collect(),
        slurm: false,
        mcp: false,
    };
    let _services = if spec.api.is_empty() {
        None
    } else {
        let rt = crate::api::runtime()?;
        for ep in spec.api {
            crate::api::listen(&rt, sockets.dir.path(), ep)?;
        }
        Some(rt)
    };
    let mut env = BTreeMap::new();
    for k in [
        "SLURM_JOB_ID",
        "SLURM_CPUS_PER_TASK",
        "SLURM_MEM_PER_NODE",
        "SLURM_JOB_NUM_NODES",
    ] {
        if let Ok(v) = std::env::var(k) {
            env.insert(k.to_owned(), v);
        }
    }
    let home = if task {
        super::step::task(dir, resources, &mut env)?
    } else {
        dir.join("home")
    };
    // Values of the scheduler win.
    for (k, v) in spec.env {
        env.entry(k).or_insert(v);
    }
    let script = dir.join("script");
    Sandbox {
        view: &spec.view,
        home: &home,
        network: spec.network,
        gpus: (resources.gpus > 0).then_some(resources.gpus / resources.nodes),
        limits: &Limits::default(),
        sockets: Some(&sockets),
        script: spec.script.then_some(script.as_path()),
        env: &env,
    }
    .execute(&spec.argv)
}
