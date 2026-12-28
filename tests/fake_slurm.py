#!/usr/bin/python3 -I
"""Test executable, copied under the scheduler command names."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

here = Path(__file__).parent
cmd = Path(__file__).name
args = sys.argv[1:]
db = here / "queue.json"
jobs = json.loads(db.read_text()) if db.exists() else {}
mode = (here / "mode").read_text() if (here / "mode").exists() else "execute"


# A site filter ends sbatch before it contacts Slurm, with a text of its own.
FAILED = "sbatch: error: Batch job submission failed: "
ERRORS = {
    "reject": FAILED + "Invalid qos specification",
    "reject-outage": FAILED + "Invalid qos specification",
    # Slurm records a job like this one and ends it at once. squeue -t all shows it for a while.
    "recorded": FAILED + "Requested node configuration is not available",
    "contradict": FAILED + "Requested node configuration is not available",
    # The job was accepted and has already ended when a hook of the site breaks sbatch.
    "hook": "[SITE] hook failed",
    "filter": "[SITE] Account 'other' is not available for user 'private-user'.",
    "unclear": FAILED + "Socket timed out on send/recv operation",
}


def flag(key):
    return next(arg.split("=", 1)[1] for arg in args if arg.startswith("--" + key + "="))


assert not any(k.startswith(("SBATCH_", "SRUN_", "TEST_")) for k in os.environ)
# Site plugins must be able to resolve their own helpers without inheriting the host PATH.
assert os.environ["PATH"].split(os.pathsep) == [str(here), "/usr/bin", "/bin"]
with (here / "calls").open("a") as f:
    f.write(json.dumps([cmd] + args) + "\n")

if cmd == "sbatch":
    if mode == "silent":
        sys.exit(1)
    if mode == "signal":
        os.kill(os.getpid(), signal.SIGKILL)
    # A site's own lines need not be UTF-8, and can be more than a pipe holds.
    sys.stderr.buffer.write(b"[SITE] refus\xe9\n" * (10000 if mode == "reject" else 1))
    sys.stderr.flush()
    if mode in ("killed", "disconnected"):
        # A shell reports a killed sbatch as 128 + signal, and ssh a lost connection as 255.
        sys.exit(128 + 9 if mode == "killed" else 255)
    if mode == "rewritten":
        # A site's wrapper adds a hint, but not with >&2.
        print(ERRORS["unclear"], file=sys.stderr, flush=True)
        Path("/dev/stderr").write_text("[SITE] See the documentation.\n")
        sys.exit(1)
    if mode in ERRORS and mode not in ("recorded", "contradict", "hook"):
        sys.exit(ERRORS[mode])
    assert flag("export") == "NIL" and flag("nodes") == flag("ntasks")
    if flag("nodes") != "1":
        assert flag("ntasks-per-node") == "1"
    assert "--no-requeue" in args and "--parsable" in args
    script = Path(args[-1])
    assert script.parent == Path(flag("chdir")) == Path.cwd()
    assert script.read_text().startswith("#!/bin/sh\nexec ")
    assert "#SBATCH" not in script.read_text()
    job_id = str(7001 + len(jobs))
    job = jobs[job_id] = dict(name=flag("job-name"), state="PENDING", elapsed=0, code="0:0")
    if mode == "execute":
        # Run the actual trusted launcher in a clean batch environment.
        with open(flag("output"), "wb") as out, open(flag("error"), "wb") as err:
            proc = subprocess.run(
                ["/bin/sh", str(script)],
                stdout=out,
                stderr=err,
                timeout=10,
                env={
                    "SLURM_JOB_ID": job_id,
                    "SLURM_JOB_NUM_NODES": flag("nodes"),
                    "SLURM_CPUS_PER_TASK": flag("cpus-per-task"),
                    "SLURM_MEM_PER_NODE": flag("mem").removesuffix("M"),
                },
            )
        job.update(
            state="COMPLETED" if not proc.returncode else "FAILED",
            elapsed=13,
            code=str(proc.returncode) + ":0",
        )
    if mode == "recorded":
        job.update(state="FAILED", code="1:0", recent=True)
    if mode == "hook":
        job.update(state="COMPLETED", elapsed=9, recent=True)
    db.write_text(json.dumps(jobs))
    if mode in ERRORS:
        sys.exit(ERRORS[mode])
    print("lost-response" if mode == "lost" else job_id + ";fake")
elif cmd == "srun":
    assert flag("export") == "ALL" and flag("kill-on-bad-exit") == "1"
    assert flag("ntasks-per-node") == "1" and "--exact" in args
    assert flag("nodes") == flag("ntasks") == os.environ["SLURM_JOB_NUM_NODES"]
    assert flag("cpus-per-task") == os.environ["SLURM_CPUS_PER_TASK"]
    assert args[-3:-1] == ["__worker", "--task"]
    assert Path(args[-4]) == Path.cwd().parent / "worker"
    assert Path(args[-1]) == Path.cwd()
    processes = []
    for rank in range(int(flag("nodes"))):
        env = dict(
            os.environ,
            SLURMD_NODENAME=f"node{rank}",
            SLURM_NTASKS=flag("ntasks"),
            SLURM_NODEID=str(rank),
            SLURM_PROCID=str(rank),
            SLURM_LOCALID="0",
            SLURM_STEP_ID="0",
        )
        processes.append(subprocess.Popen(args[-4:], env=env))
    sys.exit(max(p.wait(timeout=8) for p in processes))
elif cmd == "squeue":
    if mode in ("outage", "reject-outage"):
        sys.exit(1)
    if (here / "cluster").exists():
        print("CLUSTER: test")
    print("JOBID|NAME|STATE")
    for n, job in jobs.items():
        shown = job["state"] in ("RUNNING", "PENDING") or job.get("recent")
        if job["name"] in flag("name").split(",") and shown:
            print("|".join([n, job["name"], job["state"]]))
elif cmd == "sacct":
    if mode == "accounting-down":
        sys.exit(1)
    for n, job in jobs.items():
        match = (
            n in flag("jobs").split(",")
            if any(a.startswith("--jobs=") for a in args)
            else job["name"] in flag("name").split(",")
        )
        if match:
            print("|".join([n, job["name"], job["state"], str(job["elapsed"]), job["code"]]))
elif cmd == "scancel":
    n = args[-1]
    assert jobs[n]["name"] == flag("name")
    jobs[n].update(state="CANCELLED", code="0:15")
    db.write_text(json.dumps(jobs))
else:
    raise AssertionError(cmd)
