# hpcbox

A standalone Rust command for running coding agents and research workloads on Linux. Each sandbox gets a private home, temporary files and process tree. You choose the workspace, data mounts, model access and Slurm privileges. Project commands default to offline execution with no scheduler access. The optional `agent` command lets a separate, signed-in CLI reach its provider.

Use one prepared directory per assignment. **The workspace is writable by default and changes go straight to the host.** Every file in it is visible, including hidden files, tokens and Git history. Keep the source benchmark, other runs, dashboard data, credentials and policies outside it.

## Install or update on Linux

Run this from any directory on a Linux x86-64 host with glibc 2.34 or newer. Use Bash and [GitHub CLI](https://cli.github.com/) (`gh`) signed in to an account with read access to this private repository.

```bash
(installer=$(gh api --hostname github.com -H 'Accept: application/vnd.github.raw+json' 'repos/sheepy928/hpcbox/contents/install.sh?ref=main') && bash -c "$installer")
```

The [installer](https://github.com/sheepy928/hpcbox/blob/main/install.sh) verifies the [latest release](https://github.com/sheepy928/hpcbox/releases/latest) and installs a standalone binary at `~/.local/bin/hpcbox`. It also upgrades 0.3.x installations there. No checkout, Rust toolchain or root access is needed. If your shell cannot find `hpcbox`, run `export PATH="$HOME/.local/bin:$PATH"`.

From 0.4.0 onward, update from any project. The command updates the copy you invoke. Use `~/.local/bin/hpcbox update` to select this installation explicitly.

```bash
hpcbox update --check   # show installed and latest stable versions
hpcbox update           # install only a newer stable version
hpcbox doctor           # verify the sandbox on this node
```

`hpcbox update` uses `gh` to read release metadata and fetch the matching binary from `sheepy928/hpcbox`. It checks the size, GitHub SHA-256 digest and reported version before replacing the executable atomically. `--force` permits reinstalling the same version. Downgrades are skipped. No background update checks run. The executable and directory must be owned by you and protected from shared writes. Keep your Git checkout, example policies and existing run state separate from the installation. They stay unchanged during updates.

## Try the binary

From a Git checkout, run `make build` in the repository root first to create `bin/hpcbox`. See [Build, verify and move](#build-verify-and-move) for prerequisites. The release archive already includes the binary.

On a compute node, start in the extracted `hpcbox/` directory or this project's directory. For a standalone installation on your PATH, skip the first two lines. The supplied Linux x86-64 binary needs glibc 2.34 or later, libgcc, `/usr/bin/bwrap`, working user namespaces and Linux `close_range` with `CLOSE_RANGE_CLOEXEC`. No Docker daemon, root access or Rust installation is needed to run the binary.

```bash
BOX_HOME="$PWD"
export PATH="$BOX_HOME/bin:$PATH"
hpcbox doctor
work="$(mktemp -d)"
hpcbox run -w "$work" -- python3 -c 'import os; print(os.getcwd(), os.environ["HOME"])'
hpcbox run -w "$work" -- bash -c 'echo hello > result.txt'
cat "$work/result.txt"
```

The Python command should print `/work /home/box`. The test directory belongs to you. Without `--state` each invocation gets a fresh home. For your own projects, choose a new private state directory *beside* the workspace to resume the same home later.

```bash
run="$(mktemp -d)"
mkdir "$run/work" "$run/inputs" "$run/results"
hpcbox plan -w "$run/work" --state "$run/state" \
  --ro "$run/inputs=/inputs" --rw "$run/results=/results"
hpcbox run -w "$run/work" --state "$run/state" \
  --ro "$run/inputs=/inputs" --rw "$run/results=/results" -- bash
```

`plan` validates paths and shows environment names. It creates no state and executes no payload. `run` passes argv directly. Use `bash -c` explicitly for shell syntax. Add `--read-only` to prevent workspace changes, `--timeout 600` for a ten-minute session or `--tool "$(command -v uv)"` for a single extra executable. A virtual environment may require its own dependencies and data mounts.

## Run Python offline

This example creates a Python environment in a disposable workspace, reads three numbers from a separate dataset and writes a score to an output directory. It uses the standalone `uv` executable from the host and Python from the guest's system directories.

```bash
trial="$(mktemp -d)"
mkdir "$trial/work" "$trial/data" "$trial/results"
printf '3 4 5\n' > "$trial/data/input"
cat > "$trial/work/calculate.py" <<'PY'
from pathlib import Path
numbers = [int(s) for s in Path("/data/input").read_text().split()]
Path("/results/score").write_text(str(sum(x*x for x in numbers)) + "\n")
PY
hpcbox run -w "$trial/work" -c "$BOX_HOME/examples/offline.toml" \
  --tool "$(command -v uv)" --ro "$trial/data=/data" --rw "$trial/results=/results" \
  -- bash -ec '
    uv venv --offline --no-python-downloads --python /usr/bin/python3 .venv
    .venv/bin/python calculate.py
  '
cat "$trial/results/score"  # 50
```

For additional packages, mount a directory of approved wheels with `--ro /absolute/wheels=/wheels` and run `uv pip install --offline --no-index --find-links /wheels -r requirements.txt` in the guest. Use a separate environment and writable cache per trial.

## Use a Codex or Claude Code subscription

`hpcbox agent` runs the official standalone Linux CLI with a fresh profile on every invocation. It reads only the selected file-backed subscription login into the client. Personal skills, instructions, settings, hooks, history, API keys and user-configured MCP servers stay out. The client starts in an empty directory so project-specific agent settings aren't auto-loaded either. A tool can still read any file in the workspace.

Use a trusted `PATH` or specify the standalone executable with `--client-bin /absolute/path`. Start with an existing sign-in and a prepared workspace. These checks run offline, print only the client and login type plus an offline indicator, and consume no model quota.

```bash
hpcbox agent codex  -w "$work" --check
hpcbox agent claude -w "$work" --cswap 5 --check
```

Omit `--cswap` to use the default Claude Code login. A positive slot number selects an existing Claude OAuth profile in the Linux cswap store. The active slot uses the verified default profile. An inactive slot needs an existing, current [cswap session](https://github.com/realiti4/claude-swap/blob/main/docs/session-mode.md). hpcbox checks identity and stale markers, leaves the active account unchanged and never falls back to another slot. Codex uses its own ChatGPT sign-in.

**Real prompts use subscription quota.** The signed-in CLI has host networking. It receives project data through hpcbox tools in a separate sandbox. Project commands run without networking unless permitted by policy or `--network host`. The tools can edit the workspace and use any granted Slurm privileges without asking again. Use `--read-only` for review work.

```bash
hpcbox agent codex -w "$work" --read-only -- "Review this project and summarize its tests."
hpcbox agent claude -w "$work" --cswap 5 -- "Write a small CPU smoke test and run it."
```

Pass a single prompt after `--` or pipe it on stdin. Add `--model NAME` to select a model or `--json` to stream native CLI events. Treat transcripts as private. `--plan` validates the selection and shows the workspace policy without starting a client. `--check` confirms local sign-in only. Neither verifies provider access, remaining quota or future refresh.

### Long runs and Slurm

By default the login is read-only and hpcbox withholds the refresh token. A short run can fail when its access token expires. For long runs, **add `--refresh` and reserve that login for one controller**. The official CLI can then renew its tokens. hpcbox saves validated changes back to the selected login during the run and at exit. Avoid simultaneous use from another CLI, machine or copy of the same login, including cswap switches. A revoked or expired grant still requires signing in again. See [login storage and recovery](POLICY.md#subscription-logins).

```bash
hpcbox agent codex -w "$work" --refresh -- "Implement the feature and run the full test suite."

# Use a fresh shared RUN directory and a reviewed Slurm-only POLICY as described below.
hpcbox agent claude --cswap 5 --refresh -w "$RUN/work" --state "$RUN/state" \
  -c "$POLICY" --plan
hpcbox agent claude --cswap 5 --refresh -w "$RUN/work" --state "$RUN/state" \
  -c "$POLICY" -- "Submit one CPU smoke test, monitor it and verify the log against a local calculation."
```

Both clients support the same Slurm policy. `--state` retains the job ledger and filesystem layout. Both the CLI and workspace tools still get fresh homes. The built-in `shell` tool starts a Bash command in the workspace on each call. When Slurm is enabled the `hpcbox` tool provides jobs, submit, status, wait, logs and cancel. No wrapper script, API key or hand-written MCP configuration is needed. Omit profiles with an `entrypoint` or `[[api]]` section when using `agent`.

## Run a coding agent with an API key

Use a dedicated host API key with an appropriate provider spending limit. The example profiles configure a fixed local model route inside the isolated network. The host proxy supplies the real key. These commands send prompts and context to the configured provider and may incur charges. They do not use your personal login files.

```bash
# Set OPENAI_API_KEY in the host environment before launching. Use Bash here.
codex_exe="$(command -v codex)"
codex_tools=(--tool "$codex_exe")
codex_dir="$(dirname "$(dirname "$(readlink -f "$codex_exe")")")"
if [[ -x "$codex_dir/codex-resources/bwrap" ]]; then
  codex_tools+=(--tool "$codex_dir/codex-resources/bwrap")
fi
hpcbox run -w "$work" -c "$BOX_HOME/examples/codex.toml" \
  "${codex_tools[@]}" -- exec --skip-git-repo-check -m gpt-5 "Summarize the files here"

# Set HOST_ANTHROPIC_API_KEY on the host.
hpcbox run -w "$work" -c "$BOX_HOME/examples/claude.toml" \
  --tool "$(command -v claude)" -- -p "Summarize the files here"

# Adapt the OpenCode model and origin in your own copy and set LAB_API_KEY.
hpcbox run -w "$work" -c "$BOX_HOME/examples/opencode.toml" \
  --tool "$(command -v opencode)" -- run "Summarize the files here"
```

These presets target standalone Linux executables. If your CLI is a thin script, also provide its interpreter and packages at the expected guest paths. Codex uses a custom HTTP Responses provider. Claude uses Messages. OpenCode expects an OpenAI-compatible Chat Completions server, initially on the host's `127.0.0.1:8000`. Choose a model your deployment serves. The sandbox leaves the CLI's own approval settings in place.

On the tested Skipjack node, Codex needed its packaged `bwrap` for its own shell sandbox. The extra `--tool` grants the guest read-only access to that executable. hpcbox still launches the outer sandbox with `/usr/bin/bwrap`. Verify the complete tool path with `python3 -I tests/agents.py bin/hpcbox codex` after changing client versions. The test asks the installed CLI to read a temporary file and checks that the local mock model receives the contents.

## Let an agent use Slurm

The trusted launcher communicates with Slurm. An agent gets access to a private socket for this run. New jobs run under a copy of the same binary with the assignment's mounts and a separate home. Jobs cannot use the agent's broker or inference socket. The job's own model proxy is optional.

1. Copy [examples/skipjack.toml](examples/skipjack.toml) to a trusted directory. Select the site's Slurm binary directory, approved partitions, account, any required billing acknowledgement and limits. An unset account may use the site's default.
2. Place `work` and `state` on shared storage visible from the batch nodes. Use a fresh `state` for each run. It stores a worker executable, so it needs an executable filesystem. All nodes need compatible Bubblewrap and system libraries.
3. Inspect the plan. Add a second `-c` for your agent profile to give that agent the same scheduler access.

```bash
# Set RUN to the absolute, shared path of one run and POLICY to your reviewed policy.
hpcbox plan -w "$RUN/work" --state "$RUN/state" -c "$POLICY"
hpcbox run  -w "$RUN/work" --state "$RUN/state" -c "$POLICY" -- bash
```

Inside that shell, these commands submit a **real, chargeable** CPU job and follow it. Use the ticket returned by `submit`. Tickets start at 1 within each state.

```bash
hpcbox submit --cpus 2 --mem-mb 4096 --minutes 5 -- python3 experiment.py
hpcbox jobs
hpcbox status 1
hpcbox wait 1 --timeout 900
hpcbox logs 1
hpcbox logs 1 --stderr
```

For GPUs use `hpcbox submit --gpus 1 --cpus 4 --mem-mb 16000 --minutes 30 --script train.sh`. This snapshots the Bash script when submitted. Sizes you leave out come from the script's `#SBATCH` lines. The broker generates all Slurm options, so other `#SBATCH` lines have no effect. The reply lists them. Files that the script later reads from the workspace stay live. `hpcbox cancel 1` requests cancellation of that run's ticket 1. If Slurm refuses a job, `submit` says why and the slot is free again. Jobs may outlive the agent. After the session exits, use `hpcbox --state "$RUN/state" jobs` or `status`, `wait`, `logs` and `cancel` on the host. Only one controller may hold a state at once.

For independent local CPU and memory enforcement, start the launcher in a Slurm job or step with a site-enforced allocation. The built-in process limits have narrower scope. See [the policy guide](POLICY.md) for exact semantics, failure recovery and limitations.

### Train across two nodes

hpcbox supports one sandboxed Slurm task per node. `max_nodes` defaults to 1. With `max_nodes = 2`, hpcbox uses the trusted `srun` in `slurm.bin_dir`. The agent gets one ticket for the entire allocation. **CPU, memory and GPU flags are job totals** and must split evenly. The following example requests one GPU, two CPUs and 8 GiB per node for five minutes.

For trusted distributed training, configure these values in the existing `[slurm]` table of a fresh policy. Keep the controller on its private network. **Host networking lets workers reach host services and other network destinations.** Review the trainer first, mount the reviewed copy and dependencies read-only, and avoid loading executable code from the shared workspace. The command restriction checks the exact argument list and rejects `--script` submissions. See [the multi-node policy](POLICY.md#multi-node-jobs).

```toml
max_nodes = 2
max_gpus = 2
max_cpus = 4
max_mem_mb = 16384
max_minutes = 5
max_jobs = 1
max_active = 1
gpu_minutes = 10
job_network = "host"
allowed_argv = ["/opt/pt/bin/python", "-I", "-B", "-u", "/approved/train.py"]
```

Mount the reviewed trainer directory at `/approved`, Python environment at `/opt/pt` and inputs at `/data` with `--ro`. Each worker gets its own home and shares `/work`. This command inside the agent session submits a real job.

```bash
hpcbox submit --nodes 2 --gpus 2 --cpus 4 --mem-mb 16384 --minutes 5 -- \
    /opt/pt/bin/python -I -B -u /approved/train.py
```

Use `RANK` for the global data shard and `LOCAL_RANK` for the local CUDA device. Each node sees a single device at `cuda:0`. Set up rendezvous inside the program, for example with a unique `file:///work/.rdzv-JOB_ID` path on a shared filesystem with locking. On the two Skipjack A100 nodes tested, `NCCL_SOCKET_IFNAME="=ens0"` selected the cluster interface. An automatic choice advertised a link-local address on one node and stalled. Verify interface names before reusing this setting elsewhere.

### Verify a real worker

The optional [CPU](tests/live/cpu.py) and [CUDA](tests/live/gpu.py) probes use system Python 3.9+ and a read-only workspace. The GPU probe uses the NVIDIA driver directly and requires a device supporting PTX target `sm_75` or later. Both expect a single CPU, no worker API and a private network. They run only when explicitly submitted. A live agent uses model quota and scheduled jobs may incur charges.

Use a new directory on shared storage for each trial. Copy the chosen probe to `$RUN/work/probe.py`. Set the trusted Slurm policy to allow one job, one active ticket, one CPU and the corresponding limits below. Start with CPU access only. For the GPU trial allow one GPU and two GPU-minutes.

```bash
# $RUN is a fresh private directory, $POLICY is a reviewed Slurm config.
mkdir "$RUN/work"
cp "$BOX_HOME/tests/live/cpu.py" "$RUN/work/probe.py"
hpcbox run --read-only -w "$RUN/work" --state "$RUN/state" \
  -c "$POLICY" -c "$BOX_HOME/examples/opencode.toml" \
  --tool "$(command -v opencode)" -- run --format json \
  "Use bash to run hpcbox submit --cpus 1 --mem-mb 1024 --minutes 1 --gpus 0 -- python3 /work/probe.py exactly once. Then run hpcbox status 1, hpcbox wait 1 --timeout 80 --interval 12 and hpcbox logs 1. If the job fails, check hpcbox logs 1 --stderr. Report the Slurm ID, exit code and measured result. Never resubmit."
```

First configure the OpenCode profile for a real endpoint and model as described above. For the second trial use a fresh run directory, `gpu.py`, the GPU policy and `--mem-mb 2048 --minutes 2 --gpus 1` in the prompt. If the wait times out, keep monitoring the same ticket. Compare the agent's output with `hpcbox --state "$RUN/state" jobs` after the session and with `sacct -X -j JOB_ID`. Expected results are a CPU sum of `333333833333500000` and a GPU checksum of `22898116608` across 4,096 verified elements.

## Use the RCB layout

Start with a **prepared copy of one assignment**. The following uses a receipt with guest paths and existing directories for outputs. Add the matching sandbox prompt and subset as read-only mounts when needed.

```bash
hpcbox run -c "$BOX_HOME/examples/rcb.toml" \
  -w "$RUN/workspace" --state "$RUN/state" \
  --ro "$RUN/workspace.assignment.json=/rcb/workspace.assignment.json" \
  --rw "$RUN/results=/rcb/results" --rw "$RUN/log=/rcb/log" -- bash
```

This is an independent runner. It preserves the path convention. The profile's `job_env` hands its cache settings to batch jobs as well. The current RCB dashboard still owns its own scheduling, policies, prompts, transcripts and trace data. Keep using its launcher for runs that require `rcb-submit` or dashboard accounting. A new workflow can use `hpcbox submit` and the other commands above. Record policy and runtime changes as distinct experimental conditions.

## Build, verify and move

The project builds separately from any parent repository with a complete Rust toolchain, version 1.84 or newer, a C compiler and a linker. Keep the lockfile. On Skipjack, verify the chosen Rust module includes its standard library.

```bash
make build         # produces bin/hpcbox
make check         # rustfmt, Clippy, Rust tests and offline installer tests
make integration   # real local bwrap, temporary files, simulated Slurm and model endpoints
make agents        # optional installed CLIs reading a file with local mock models
make startup       # optional installed Codex and Claude startup in an offline network namespace
make bundle        # standalone binary, archive and both SHA-256 files in dist/
```

The [Linux workflow](https://github.com/sheepy928/hpcbox/actions/workflows/linux.yml) runs on pull requests to `main`, pushes to `main` and manual dispatches. It runs `make check`, builds and checks the binary and archive, then uploads them as workflow artifacts. To publish an update, increase the stable `X.Y.Z` version in `Cargo.toml`, run `cargo check` to refresh `Cargo.lock`, and commit both. A successful build of the current `main` publishes the higher version as a GitHub release with a `vX.Y.Z` tag. Rebuilding an existing version leaves its release unchanged.

The integration tests use Python 3.9+, Bash and curl. `python3 -I tests/native.py bin/hpcbox` exercises subscription mode, simulated token rotation and conflict handling with stand-in clients. `make startup` requires both official executables and `unshare`. It checks for a Codex turn and Claude's tool registration before the expected offline inference failure or timeout. `python3 -I tests/agents.py bin/hpcbox codex` tests one API preset. These tests use synthetic credentials, temporary workspaces and local fixtures. No real job submission is needed. The test scripts are separate from the Rust runtime.

For use in another project copy `bin/hpcbox` and the desired profiles or extract the archive. Check `hpcbox doctor` on each class of node. At JHU, follow [ARCH's compute-node guidance](https://docs.arch.jhu.edu/en/latest/4_Support/Citizen.html). For IA2 or another site that restricts unprivileged namespaces, an administrator may need to enable the packaged Bubblewrap runtime. hpcbox refuses to run the workload if the requested isolation cannot be established.
