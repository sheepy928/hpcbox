from pathlib import Path
import sys, os, json, socket, time

job_id = int(os.environ["SLURM_JOB_ID"])
assert job_id > 0 and int(os.environ["SLURM_CPUS_PER_TASK"]) == 1
assert Path.cwd() == Path("/work") and Path.home() == Path("/home/box")
assert not os.access("/work", os.W_OK)
assert socket.gethostname() == "hpcbox"
assert not Path("/run/munge").exists()
assert not any(Path("/run/hpcbox").iterdir()) and not Path("/tools/opencode").exists()
assert not any(
    k in os.environ
    for k in ("LAB_API_KEY", "GATEWAY_KEY", "OPENCODE_CONFIG_CONTENT", "OPENAI_API_KEY")
)
interfaces = [n for i, n in socket.if_nameindex()]
assert interfaces == ["lo"]
report = dict(
    slurm_id=job_id,
    cpus=int(os.environ["SLURM_CPUS_PER_TASK"]),
    hostname=socket.gethostname(),
    interfaces=interfaces,
    workspace_writable=False,
    broker_visible=False,
    agent_key_present=False,
    python=sys.version.split()[0],
)
assert not list(Path("/dev").glob("nvidia*"))
n = 1000000
v = sum(i * i for i in range(1, n + 1))
assert v == n * (n + 1) * (2 * n + 1) // 6
report.update(kind="cpu", n=n, sum_of_squares=v, passed=True)
print(json.dumps(report, sort_keys=True), flush=True)
# Keep a brief observation window for the agent to see RUNNING.
time.sleep(6)
