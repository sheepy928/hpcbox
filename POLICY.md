# hpcbox policy and security model

## Trust boundary

Use hpcbox to limit accidental cross-run access and to delegate a bounded set of actions on a Linux compute cluster. The operator controls the binary, the profile files, their parent directories, the Slurm tools and private storage. A guest controls its code, output and every writable mount. Treat logs, checkpoints, home files and generated code as untrusted even after the guest exits.

Linux namespaces share a host kernel. The launcher relies on the site's kernel, Bubblewrap, Slurm and device configuration. There is no VM boundary, custom syscall filter, separate host account, or automatic protection against machine-level denial of service. The tool hasn't had an independent security audit. For intentionally hostile workloads use site-approved stronger isolation. Keep host and guest software patched.

```text
Trusted controller on a compute node
  ├── protected run state, policy, submission ledger and worker copy
  ├── filtered HTTP proxy ────────────────► configured model service
  ├── scoped job broker ─────────────────► real Slurm ───► trusted worker
  │       ▲                                                   │
  │  per-session Unix socket                             fresh Bubblewrap
  │       │                                                   │
  └── Bubblewrap agent ─────── shared assignment files ─── batch payload
```

The controller creates the broker socket outside the guest tree and mounts that socket file into the agent. Socket possession plus matching peer UID supplies run-specific authority. A session never receives a reusable scheduler token. Each worker creates its own sandbox. It receives no agent home, broker socket or agent proxy. Nested submission is deliberately unsupported.

## Host updates

Only an explicit `hpcbox update` invocation on the host downloads a replacement. Use a trusted `gh` executable and a trusted installation directory. The updater trusts the private `sheepy928/hpcbox` repository, its release workflow and GitHub's authenticated [release asset metadata](https://docs.github.com/en/rest/releases/assets). The SHA-256 check detects damaged or mismatched downloads. A compromised publisher could replace both the binary and its digest. The updater never asks for a Codex or Claude login. It probes the verified executable with `--version` and an empty environment before renaming it over the running copy. An interrupted download or failed validation leaves the old binary in place.

## Filesystem and process model

- hpcbox requires Bubblewrap at `/usr/bin/bwrap`. It requests user, PID, IPC and UTS namespaces, starts a new terminal session, drops capabilities and uses `--die-with-parent`. Default networking is a fresh namespace. Non-stdio inherited descriptors are marked close-on-exec. Stdin, stdout and stderr are shared intentionally.
- The guest sees read-only `/usr`, usual system library and command directories, selected system certificates, fonts, timezone and loader configuration. It gets synthetic user and group entries, a minimal `/dev` and a private `/proc`, `/tmp` and `/dev/shm`. `/tmp` is a directory below the node's own `/tmp`. It uses disk rather than the job's memory, has that filesystem's mount options and is removed when the sandbox ends. SIGKILL or a node failure can leave it behind as `/tmp/hpcbox-*`. `/dev/shm` is memory and counts against the Slurm job. The guest can still learn some host metadata such as kernel details and source paths in mount information.
- The guest has no blanket mount of the host root, home, project hierarchy or `/run`. The MUNGE socket and host Slurm configuration under `/etc` are absent. The trusted executable is mounted as `/box/bin/hpcbox`. Some systems install Slurm executables in `/usr`. Authority depends on the absence of direct scheduler access, including network and authentication channels.
- `--workspace DIR` is a bind mount. The guest starts there. `--read-only` protects that mount. `--ro HOST=GUEST` and `--rw HOST=GUEST` add existing regular files or directories. Host paths are canonicalized. Nested or overlapping sources and guest destinations are refused. Use absolute guest paths outside system directories.
- Mount only reviewed trees. A read-only bind still allows reading data and interacting with sockets present in that tree. Check for hidden credentials, linked files, nested mounts and host control sockets. Keep parent directories protected against replacement and avoid sharing writable directories, dependencies or caches across trials. Use a separate workspace copy to protect original data.
- `--state` must be a dedicated private directory owned by you, outside all mounts. It must be empty on first use or nonexistent. The launcher locks the file `lock` in it for the whole session. A second process is refused, also on another node that mounts the same storage. Future sessions must match the saved filesystem layout and Slurm settings when enabled. The ledger, immutable launch inputs and executable live outside the writable home. Keep the state private and on a filesystem supporting advisory locks on files between nodes, atomic renames and execution. If a node crashed during a session and the state stays busy, delete `lock` after making sure that no controller is running. Anyone controlling it can affect future launches. A state retains its original worker snapshot. Start a fresh state after a binary or tool upgrade.
- The default home is disposable. A persistent home is writable by the agent and can contain shell startup files or cached CLI data. Never reuse it across trust levels. Each batch job has a separate home. Persistent files and logs have no built-in disk quota. Delete a run's state only after every job is reconciled and ended.
- SIGINT, SIGHUP, SIGQUIT, SIGTERM and local session timeout end the Bubblewrap process tree. They do not cancel already submitted jobs. Keep the shared state and accessible mounts in place until the jobs finish.

## Composing a policy

Use explicit `-c path/to/file.toml` options. No profile is discovered in an untrusted workspace. File paths for `workspace`, `state` and mount sources resolve relative to the profile containing them. CLI paths are relative to the caller. Shell-style environment expansion is absent in TOML. Repeated profiles concatenate `mounts`, `path_prepend`, `api`, `inherit` and `job_env` and combine distinct keys in `env`. Other duplicate settings and unknown fields are errors.

```toml
workspace = "trial/work"
state = "trial/state"
workspace_target = "/work"
read_only = false
network = "none"
gpu = false
entrypoint = ["python3", "-u"]
path_prepend = ["/opt/venv/bin"]
inherit = ["LANG"]
job_env = ["PIP_NO_INDEX"]

[env]
PIP_NO_INDEX = "1"

[[mounts]]
source = "trial/inputs"
target = "/inputs"

[[mounts]]
source = "trial/results"
target = "/results"
writable = true

[[mounts]]
source = "trial/instructions.md"
target = "/instructions.md"
agent_only = true

[limits]
timeout_secs = 1800
cpu_secs = 1200
address_space_mb = 8192
file_size_mb = 1024
open_files = 512
```

An entrypoint is a literal prefix for the argv after `--`. Without one, a guest command is required. CLI workspace, state, timeout and network options take precedence over file defaults. `--read-only` and `--gpu` enable their corresponding flags. `--tool FILE` shares one executable read-only at `/tools/<filename>` with the agent only. To make a tool available to both roles, use a regular read-only mount instead. Guest PATH starts with `/box/bin`, followed by `path_prepend`, `/tools` and standard binary directories.

Environment construction starts from an empty set. The launcher sets a minimal identity, locale, terminal, PATH, `TMPDIR` and `HPCBOX_WORKSPACE`. `--env NAME` passes the actual named host value through. `--set NAME=VALUE` passes a literal that can also appear in process listings. Use both with care. Agent variables are excluded from batch jobs, except those that `job_env` names. It takes variables with a literal value from `[env]` or `--set`, for example cache paths. With a `[slurm]` table it refuses host variables passed with `inherit` or `--env`, because the state keeps the values in plain text. Use `--set` to change such a variable for one run. Batch jobs also receive selected scheduler metadata and GPU visibility when applicable. Core dumps are disabled. `cpu_secs`, `address_space_mb`, `file_size_mb` and `open_files` lower per-process rlimits. These are not aggregate guards. In particular, address space differs from resident RAM.

Use a site-managed Slurm allocation for CPU and memory enforcement. On clusters that enforce per-step cgroups, a trusted operator can run a session inside an existing allocation with `srun --exact --nodes=1 --ntasks=1 --cpus-per-task=4 --mem=8G /absolute/path/hpcbox run -w /absolute/work -- python3 analysis.py`. Verify site configuration and policy before relying on step isolation. See [Slurm job steps](https://slurm.schedmd.com/srun.html) and [cgroup settings](https://slurm.schedmd.com/cgroup.conf.html).

## Network and model access

`network = "none"` is the default. Staging approved datasets or wheels in read-only mounts avoids general network access. `network = "host"` explicitly shares the host network, including internal services and loopback. Treat host mode as a substantial relaxation. It requires trust in the payload and the network. Batch jobs use their separate `slurm.job_network` setting.

Use a model endpoint to permit individual HTTP calls while keeping the private network. Each configured port serves a fixed trusted upstream through a Unix socket and guest loopback relay. A model proxy requires private networking for that role.

```toml
[[api]]
origin = "https://api.openai.com"
port = 8100
paths = ["/v1/responses"]
key_env = "OPENAI_API_KEY"
auth = "bearer"
max_requests = 100
```

- Clients send HTTP to `http://127.0.0.1:8100` inside the sandbox. Allowed upstream origins are HTTPS with public WebPKI roots or literal HTTP loopback addresses. A loopback service must be controlled by you. Only use a trusted origin that does not return secrets in response bodies.
- The proxy accepts GET and POST to exact paths including any literal query. It constructs the upstream URI and auth header itself. Guest cookies, Host and authorization headers are discarded. The proxy forwards a small list of content and provider headers. Streaming HTTP responses are supported. Redirects and protocol upgrades are refused. There is no general web, CONNECT or WebSocket proxy.
- Each endpoint permits four concurrent requests and buffers up to 16 MiB per request body. Connections have a 30-minute deadline. `max_requests` is an optional per-process request count. It resets on a new session or worker. It provides no dollar, token or model restriction. Use upstream quotas and endpoint-specific permissions for those. Any guest code can call an allowed route, send readable data to it and incur charges. A provider may itself offer remote tools.
- Choose `auth = "bearer"` or `"x-api-key"`. Omit credentials for an unauthenticated local service. Instead of a host environment variable, `key_file` may name a canonical absolute file under trusted storage, outside every mount and state. The file must be regular, singly linked, owned by the user, private, and at most 16 KiB. Use mode 0600 or 0400. Its path is stored in the policy. The proxy reads the value on startup.
- `[[slurm.api]]` uses the same options for each worker, with `key_file` for authenticated endpoints. Use a dedicated shared key file accessible on the compute node. The batch script can set the appropriate client base URL to its own loopback port and use a placeholder key. The worker does not inherit the controller's key variables. Validate that the worker node has an allowed route to the provider.

## Subscription logins

`hpcbox agent` splits the usual agent into two sandboxes. Trust the official executable, its helpers, the hpcbox binary, the source of the login and the operator's PATH. An executable supplied with `--client-bin` receives credentials and can make network requests. Never point it at a project script.

```text
Native CLI in /controller ─── host network ─── provider
      │
      │ stdio MCP through a private Unix socket
      ▼
Workspace tools in /work ─── scoped broker ─── Slurm workers
```

- Only the client receives the staged login. It runs with an empty, read-only working directory and a temporary home. The host home, CLI profiles, project, ledger and Slurm socket are absent. Codex receives generated settings and the hpcbox MCP server. Claude Code runs in restricted mode with only the hpcbox MCP server configured. Bundled client features and provider-managed policy can still apply.
- The second sandbox gets the reviewed workspace view, explicit tool environment, network policy and optional job broker. Its Bash tool starts in the workspace with stdin closed and returns up to 64 KiB of combined output. Calls default to 60 seconds with a 300-second maximum. Use the broker for longer work. The tools are preapproved within these boundaries. Treat every file or output visible to the tools as potentially shared with the provider.
- No native login, profile or controller home is included in the worker view or saved state. The mount policy rejects overlap with known login stores. It cannot find private copies, personal instructions or secrets you place in an unrelated project directory. Keep the input tree clean. The tool network defaults to `none`. Batch networking follows `slurm.job_network`. The signed-in client uses host networking even with `--network none`, except during the offline `--check`.

### File selection

Use owned, single-link, private regular login files (mode 0600) under trusted directories. An OS keyring alone is insufficient. The launcher reads the host path settings for selection only. It creates its own clean environment for the client.

| Selection | Host file or lookup |
| --- | --- |
| `codex` | `$CODEX_HOME/auth.json`, defaulting to `~/.codex/auth.json`. Requires ChatGPT sign-in. |
| `claude` | `.credentials.json` under `CLAUDE_SECURESTORAGE_CONFIG_DIR`, then `CLAUDE_CONFIG_DIR`, then `~/.claude` in order of preference. Requires Claude subscription OAuth. |
| `claude --cswap N` | Linux cswap 1.7 layout under `$XDG_DATA_HOME/claude-swap`, normally `~/.local/share/claude-swap`. Reads `sequence.json` and compares the selected profile's identity in `.claude.json` before using its login. |

The active cswap slot must match the default profile with no Claude path overrides. Other slots must have an existing session under `sessions/`. hpcbox rejects stale profiles, missing sessions, identity conflicts and API-key slots. It never calls cswap, imports backups, follows shared settings or switches accounts. For an inactive account with **no existing session**, initialize one with cswap first, for example `cswap run 5 --require-session --no-share --no-share-history -- --version`. Avoid applying those flags to a shared profile you want to preserve. See [cswap session mode](https://github.com/realiti4/claude-swap/blob/main/docs/session-mode.md).

### Refresh and recovery

The default read-only mode withholds the refresh token from the client. It rejects a Claude access token with five minutes or less remaining. Use `--refresh` for a long run. The CLI owns the provider exchange. hpcbox never calls a token endpoint itself. See [Codex managed authentication](https://learn.chatgpt.com/docs/auth/ci-cd-auth) and [Claude Code authentication](https://code.claude.com/docs/en/authentication).

1. hpcbox locks the selected source directory for the run, using an empty file `.hpcbox.lock` that it adds there. If it cannot add the file, a run without `--refresh` continues with a lock that only covers its own node. Readers can share the lock. A refreshing controller needs exclusive access. It stages only subscription fields in a private temporary directory under `/tmp`. Other credentials in the same file, such as third-party MCP tokens, stay on the host.
2. In refresh mode, hpcbox checks the staged file about once per second and again on shutdown, including handled signals and local timeout. When the CLI rotates tokens, hpcbox takes short commit locks, rechecks the account and compares the source subscription with its previous snapshot. It merges validated token fields into the current host file and atomically replaces it with mode 0600. It preserves unrelated fields and does not synchronize settings, session history or cswap backups.
3. If a conflicting login, broken file or busy lock prevents a safe save for five seconds, the controller fails with exit code 125. Check the account in its native CLI or cswap and renew it if necessary. Use `--check` before resuming. Consult the existing Slurm ledger before submitting more jobs. A failed controller can leave successful submissions running.

Use one refreshing process per login across machines and projects. Locks depend on the filesystem and cannot stop unrelated clients from making competing remote refresh requests. Avoid switches and background refreshes. Abrupt node failure or SIGKILL can interrupt write-back and leave sensitive temporary files. Protect host scratch storage and reauthenticate if the grant is lost, revoked or expired.

## Scheduler policy

Only an explicit `[slurm]` table enables job submissions. `--state` or `state` is required. Use appropriate site permissions and verify the requested partitions and accounts. A partition without a setting uses Slurm's default. GPU jobs use `gpu_partition` when provided and otherwise use `partition`. Account, partition, `qos` and `comment` settings accept simple identifiers.

| Setting | Default | Enforcement |
|---|---:|---|
| `bin_dir` | `/usr/bin` | Trusted directory containing sbatch, squeue, sacct, scancel and site plugin helpers. Multi-node policies also require srun here. It comes first on the broker's command search path, followed by `/usr/bin` and `/bin`. Keep it separate from state and writable mounts. |
| `max_nodes` | 1 | Nodes per job, from 1 to 1024. Each node runs one task. |
| `max_cpus` | 4 | CPUs per job |
| `max_mem_mb` | 8192 | MiB per job |
| `mem_per_cpu_mb` | 1024 | MiB for each CPU of a job that names no memory, up to `max_mem_mb` in total. Use the partition's `DefMemPerCPU` to match Slurm. |
| `max_minutes` | 60 | Requested walltime per job |
| `max_gpus` | 0 | Sum of requested GPUs across active tickets |
| `max_active` | 1 | Queued, running and unresolved tickets combined |
| `max_jobs` | 10 | Lifetime tickets, including uncertain or rejected submissions |
| `max_per_minute` | 4 | Admissions in a rolling 60-second window |
| `gpu_minutes` | Unset | Optional cumulative ceiling based on requested and accounted GPU time |
| `job_network` | `"none"` | Network mode for all workers |
| `allowed_argv` | Unset | Optional exact list of command arguments starting with an absolute guest executable. When set, scripts, substitutions and extra arguments are rejected. |

`hpcbox submit` accepts `--nodes`, `--cpus`, `--mem-mb`, `--minutes`, `--gpus` and either `--script FILE` or `-- COMMAND ARGS...`. Defaults are 1 node, 1 CPU, `mem_per_cpu_mb` for each CPU, 10 minutes and 0 GPUs. Set explicit resource values for each workload. For a script, the client in the sandbox first looks for missing values in its `#SBATCH` lines, up to the first command. It reads `--cpus-per-task`, `--ntasks`, `--ntasks-per-node`, `--mem`, `--time`, `--gpus`, `--gpus-per-node` and `--gres=gpu:N`. The reply gives the `resources` used and lists every other option under `ignored_sbatch_options`. Scripts with `--array` or `--dependency` are refused, because one independent job would do something else. Scripts must be nonempty UTF-8 Bash files of at most 128 KiB. The entire request must fit in 256 KiB. The client reads the file inside the sandbox. The trusted host never opens a guest-provided script path. Relative paths inside scripts start at the workspace.

Each submission is one [Slurm batch job](https://slurm.schedmd.com/sbatch.html) with `--export=NIL` and `--no-requeue`. hpcbox constructs a minimal launcher with a fixed worker path under protected storage. It passes argv as data, or runs the captured script via Bash inside the worker. Slurm receives no guest `#SBATCH` directives, and the broker checks sizes taken from them like any other request. Placement, CPU and memory limits, walltime, output paths and job identity belong to the broker. Arrays, arbitrary scheduler flags, interactive allocations and guest-controlled steps are outside this interface.

### Multi-node jobs

CPU, memory and GPU requests are **totals across the job**. Each must divide evenly by the number of nodes. Each node needs at least one CPU and one MiB. Walltime applies to the whole job. A request for two nodes, four CPUs, 16384 MiB and two GPUs uses two CPUs, 8192 MiB and one GPU per node. A five-minute request reserves 600 GPU-seconds. A single-node job still launches directly in the batch step.

For two or more nodes, the trusted batch process launches one `srun` step with one task per node and `--kill-on-bad-exit=1`. Each task runs a separate sandbox using the same protected worker snapshot. The home directories are private to their ranks. The workspace and non-agent-only mounts are shared. Choose distinct output names per rank. Both log streams combine all ranks, so include the rank in application messages. A protected `task-RANK.json` in the ticket directory records the host name and selected Slurm and GPU metadata for each task.

Each task receives `RANK`, `WORLD_SIZE`, `LOCAL_RANK=0`, `SLURM_PROCID`, `SLURM_NODEID`, `SLURM_LOCALID` and `SLURM_NTASKS`. The worker also forwards `SLURMD_NODENAME`, `SLURM_JOB_NODELIST` and `SLURM_STEP_ID` when provided. Use the scheduler's node identity because the UTS hostname is private. The training program arranges rendezvous, for example with a unique shared file per job. A separate private network on each node cannot carry cross-node NCCL traffic.

**Worker host networking exposes host services and available egress.** For this mode, review the training code before granting submission access. Mount that reviewed copy, interpreter, dependencies and data read-only. Use `allowed_argv` to pin the invocation. Python `-I` excludes the script directory, user site and current directory from normal import lookup. Keep writable paths out of imports, plugins, configuration and executable search paths. The command check only compares argument strings. It cannot secure a mutable script or an interpreter that evaluates arbitrary inputs. Keep the agent network private and leave host networking disabled for untrusted tasks.

For NVIDIA workloads, hpcbox binds only the numeric devices named by `SLURM_STEP_GPUS` or `SLURM_JOB_GPUS` and the NVIDIA control and UVM devices. It preserves `CUDA_VISIBLE_DEVICES` when supplied by Slurm. Use `--gpu` locally only within an existing GPU allocation. GPU batch jobs automatically request this view. Device confinement relies on Slurm cgroups and compatible host drivers. MIG, UUID-only or nonstandard device numbering needs site-specific support. Test a small allocated CUDA job before a campaign. GPU-minute accounting counts the requested GPUs and elapsed job time, irrespective of utilization or GPU type. See [Slurm GPU resources](https://slurm.schedmd.com/gres.html).

For multi-node GPU jobs, verify that the site reports the numeric device IDs local to each task in `SLURM_STEP_GPUS`. hpcbox prefers that list. The `SLURM_JOB_GPUS` fallback may reflect only the batch host. Check each protected task record against the expected local devices before a campaign.

The GPU view also exposes read-only hardware metadata from sysfs, including PCI topology, NVIDIA module information and `/sys/module/nvidia_uvm/initstate`. CUDA uses the latter to detect the loaded Unified Virtual Memory driver. A successful `nvidia-smi` query alone does not establish that CUDA kernels can run.

### Accounting and recovery

1. The controller reserves the full requested GPU time and writes a ticket before invoking `sbatch`. A 2-GPU, 30-minute request reserves 3,600 GPU-seconds. Pending jobs consume both concurrency and budget. The controller serializes admissions and holds a state lock.
2. `jobs` and `status` reconcile the ledger against the user's queue and [Slurm accounting](https://slurm.schedmd.com/sacct.html). The guest can query only its run-local tickets. The broker verifies name and ID for cancellation. A completed job that used two GPUs for 200 seconds settles at 400 GPU-seconds. Limits apply to admission. Actual costs, billing rules, scheduler intervention and job overrun remain site-dependent.
3. The controller retains a reservation if accounting is missing, delayed or unavailable. `poll_failed` means the information may be stale. A live session suppresses repeated status polls for three seconds. `wait` defaults to a 15-second interval and returns 0 on a confirmed successful job, 1 on a confirmed unsuccessful one and 124 if its optional wait timeout expires. In-flight scheduler calls can delay timeout reporting. A wait timeout leaves the job alone. `logs` returns the last 16 KiB by default as JSON. Select `--stderr` or `--bytes N` up to 65536.
4. When Slurm refuses a job, its ticket becomes `REJECTED` and keeps Slurm's reason. It no longer counts against `max_active`, `max_gpus` or `gpu_minutes`, only against `max_jobs` and `max_per_minute`. This takes a clear answer from `sbatch` and a queue without that job, or one that lists it as failed because Slurm keeps a record of it. The guest sees Slurm's own reason. Messages of the site, which can name users and accounts, only appear in hpcbox's error output on the host. A wrapper for `sbatch` in `bin_dir` must pass on the exit status and the error text of the real command.
5. A lost reply produces `UNCONFIRMED`. Check `jobs` before retrying. The broker can recover a missing ID using the run-specific job name in the queue or recent accounting, with a seven-day lookback limit. It never automatically resubmits. If it was in fact a rejection, independently verify that no submission succeeded. After the session exits use `hpcbox --state "$RUN/state" confirm-rejection 1 --verified-no-job` **only when certain**. This host-only operation rechecks the scheduler and frees the reservation if there is still no corresponding job. It records the rejection and retains the lifetime ticket count.
6. Always check outstanding jobs after an interruption. Job IDs alone are insufficient when queues recycle IDs. Keep the protected state and all mounted sources until completion. For a new run create a new directory. Provider costs and activity outside this broker have their own accounting.

The guest command's exit status is returned for normal execution. A local timeout returns 124. Controller errors use 125. Bubblewrap and CLI parsing may report other nonzero statuses. Fix a failed probe on the affected node before launching a payload.

## Design references

The filesystem layout follows the allowlist approach used by the RCB runner. Per-run scheduler authorization and private credentials draw on [Slurmtainer, sections 3 and 6](https://arxiv.org/pdf/2612.21776) and [Chaperon's scheduler proxy](https://katosh.github.io/agent_sandbox/reference/chaperon/). The broker uses a smaller typed interface so projects can grant only the operations they need. For the isolation primitives and their limitations see [Bubblewrap's security model](https://github.com/containers/bubblewrap#sandbox-security).
