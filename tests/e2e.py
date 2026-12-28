"""Linux smoke tests for a built binary. No real Slurm commands or remote APIs."""

import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest

BIN = (
    Path(sys.argv.pop(1)).resolve(strict=True)
    if len(sys.argv) > 1
    else Path("target/debug/hpcbox").resolve(strict=True)
)


class Box(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(
            prefix="hbtest-", dir=Path(os.environ.get("HPCBOX_TEST_ROOT", "/tmp")).resolve()
        )
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.work = self.root / "work"
        self.work.mkdir()
        self.state = self.root / "state"
        self.config = self.root / "config.toml"
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.environ = dict(
            PATH="/bin:/usr/bin",
            HOME=str(self.root),
            TEST_CREDENTIAL="host-test-secret",
            SBATCH_PARTITION="unwanted",
            TEST_OTHER="ambient",
            EXPORTED="shared",
        )
        (self.root / "hidden").write_text("secret")

    def invoke(self, *args, code=0, **kw):
        p = subprocess.run(
            [BIN, *args],
            env=self.environ,
            cwd=self.root,
            text=True,
            capture_output=True,
            timeout=40,
            **kw,
        )
        self.assertEqual(p.returncode, code, (args, p.stdout, p.stderr))
        return p

    def session(self, script, *options, **kw):
        return self.invoke(
            "run", "--workspace", self.work, *options, "--", "bash", "-euc", script, **kw
        )

    def test_basic(self):
        self.invoke("doctor")
        s = self.session(
            r"""
test "$PWD" = /work
test "$HOME" = /home/box
test "$EXPORTED" = shared
test -z "$(printenv TEST_OTHER TEST_CREDENTIAL SBATCH_PARTITION || :)"
test ! -e /run/munge
test ! -e /run/dbus
test ! -e /dev/nvidiactl
test ! -e /weka
test ! -e /sys
test -z "$(grep ':' /proc/net/dev | grep -v 'lo:' || :)"
test ! -e /work/broken
test -e /dev/shm
test "$(id -un)" = box
test "$(ulimit -c)" = 0
test "$(ulimit -n)" = 128
echo data > 'file name'
touch /tmp/ok /dev/shm/ok "$HOME/ok"
! hpcbox jobs
python3 -c 'print("ok")'
""",
            "--env",
            "EXPORTED",
            "--config",
            self.policy("[limits]\nopen_files=128\n"),
        )
        self.assertEqual(s.stdout.strip(), "ok")
        self.assertEqual((self.work / "file name").read_text(), "data\n")
        self.session('test ! -e "$HOME/ok"; test ! -e /tmp/ok; exit 13', code=13)
        self.session("exit 95", code=95)
        self.session("sleep 30", "--timeout", "1", code=124)

    def test_mounts_home_and_descriptor_isolation(self):
        output = self.root / "results"
        output.mkdir()
        hidden = self.root / "hidden"
        (self.work / "broken").symlink_to(hidden)
        with hidden.open() as f:
            result = self.session(
                """
test ! -e /work/broken
test ! -e /proc/self/fd/%d
! touch /work/readonly
! echo "changed" > /input
cat /input > /results/copy
echo keep > "$HOME/saved"
"""
                % f.fileno(),
                "--state",
                self.state,
                "--read-only",
                "--ro",
                f"{hidden}=/input",
                "--rw",
                f"{output}=/results",
                pass_fds=(f.fileno(),),
            )
            self.assertIn("Read-only", result.stderr)
        self.assertEqual((output / "copy").read_text(), "secret")
        self.assertFalse((self.work / "readonly").exists())
        self.assertEqual((self.state.stat().st_mode & 0o777), 0o700)
        self.session(
            'test "$(cat ~/saved)" = keep',
            "--state",
            self.state,
            "--read-only",
            "--ro",
            f"{hidden}=/input",
            "--rw",
            f"{output}=/results",
        )

    def test_project_layout(self):
        examples = Path(__file__).resolve().parents[1] / "examples"
        receipt = self.root / "receipt.json"
        receipt.write_text('{"workspace":"/rcb/workspace"}')
        results = self.root / "results"
        results.mkdir()
        logs = self.root / "logs"
        logs.mkdir()
        opts = [
            "--state",
            self.state,
            "-c",
            examples / "offline.toml",
            "-c",
            examples / "rcb.toml",
            "--ro",
            f"{receipt}=/rcb/workspace.assignment.json",
            "--rw",
            f"{results}=/rcb/results",
            "--rw",
            f"{logs}=/rcb/log",
        ]
        self.session(
            """
test "$PWD" = /rcb/workspace
test "$HF_HOME" = /rcb/workspace/.cache/huggingface
test -f /rcb/workspace.assignment.json
test ! -w /rcb/workspace.assignment.json
test ! -e /run/munge
echo result >/rcb/results/test
echo log >/rcb/log/test
""",
            *opts,
        )
        self.assertEqual((results / "test").read_text(), "result\n")
        self.assertEqual((logs / "test").read_text(), "log\n")
        self.assertIn(
            "different filesystem", self.session("true", "--state", self.state, code=125).stderr
        )

    def test_parallel_sessions(self):
        # Both processes hold the same address until the parent observes both.
        # A global port allocator or a shared /tmp would break parallel rollouts.
        probe = r"""
from pathlib import Path
import json, os, socket, sys
with socket.socket() as server:
    server.bind(('127.0.0.1', 18175))
    server.listen()
    paths = [Path('/tmp/item'), Path.home() / 'item', Path('item')]
    for p in paths:
        p.write_text(sys.argv[1])
    namespaces = {k: os.readlink('/proc/self/ns/' + k) for k in ('pid','net','ipc','uts')}
    Path('ready').write_text(json.dumps(namespaces))
    assert sys.stdin.readline().strip() == 'check'
    assert all(p.read_text() == sys.argv[1] for p in paths)
"""
        sessions = {}
        try:
            for tag in ["first", "second"]:
                work = self.root / tag
                work.mkdir()
                sessions[work] = subprocess.Popen(
                    [BIN, "run", "-w", work, "--timeout", "15", "--", "python3", "-c", probe, tag],
                    cwd=self.root,
                    env=self.environ,
                    stdin=subprocess.PIPE,
                    text=True,
                )
            for _ in range(250):
                if all((w / "ready").is_file() and (w / "ready").stat().st_size for w in sessions):
                    break
                self.assertTrue(all(p.poll() is None for p in sessions.values()))
                time.sleep(0.04)
            first, second = [json.loads((w / "ready").read_text()) for w in sessions]
            for key in first:
                self.assertNotEqual(first[key], second[key], key)
            for work, process in sessions.items():
                process.communicate("check\n", timeout=5)
                self.assertEqual(process.returncode, 0)
                self.assertEqual((work / "item").read_text(), work.name)
        finally:
            for process in sessions.values():
                if process.poll() is None:
                    process.terminate()
                process.communicate(timeout=5)

    def test_lifecycle(self):
        process = subprocess.Popen(
            [
                BIN,
                "run",
                "-w",
                self.work,
                "--state",
                self.state,
                "--",
                "sh",
                "-c",
                "touch ready; sleep 2; touch leaked",
            ],
            cwd=self.root,
            env=self.environ,
        )
        try:
            for _ in range(100):
                if (self.work / "ready").exists():
                    break
                time.sleep(0.03)
            self.assertTrue((self.work / "ready").exists())
            self.assertIn("busy", self.session("true", "--state", self.state, code=125).stderr)
            process.send_signal(signal.SIGTERM)
            self.assertEqual(process.wait(timeout=5), 143)
            time.sleep(2.2)
            self.assertFalse((self.work / "leaked").exists())
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=5)

    def test_tmp_is_on_disk_and_removed(self):
        # A tmpfs would be a device of its own. The leftovers are read-only directories
        # and a process that is still writing when the session ends.
        mode = self.work.stat().st_mode
        out = self.session(
            r"""
mkdir -p /tmp/closed/deep "$HOME/closed"
touch /tmp/closed/deep/file "$HOME/closed/file"
ln -s "$HOST_WORK" /tmp/closed/link
chmod 555 /tmp/closed/deep "$HOME/closed"
chmod 0 /tmp/closed
setsid sh -c 'i=0; while :; do i=$((i+1)); : > /tmp/file$i; done' > /dev/null 2>&1 &
stat -c %d /tmp
awk '$5 == "/tmp" || $5 == "/home/box" {print $4}' /proc/self/mountinfo
""",
            "--set",
            f"HOST_WORK={self.work}",
        ).stdout.split()
        self.assertEqual(int(out[0]), os.stat("/tmp").st_dev)
        self.assertEqual(len(out), 3)
        for source in out[1:]:
            name = next(part for part in Path(source).parts if part.startswith("hpcbox-"))
            self.assertFalse((Path("/tmp") / name).exists(), source)
        self.assertEqual(self.work.stat().st_mode, mode, "cleanup followed a link")

    def test_deep_leftovers_are_removed(self):
        # With recursion, every level would take stack space and an open file.
        out = self.session(
            r"""
awk '$5 == "/tmp" {print $4}' /proc/self/mountinfo
python3 - <<'PY'
import os
os.chdir("/tmp")
for _ in range(60000):
    os.mkdir("hpcbox-0")
    os.chdir("hpcbox-0")
open("file", "w").close()
PY
exit 3
""",
            code=3,
        )
        self.assertEqual(out.stderr, "")
        name = next(p for p in Path(out.stdout.strip()).parts if p.startswith("hpcbox-"))
        self.assertFalse((Path("/tmp") / name).exists())

    def test_state_lock(self):
        # A mistyped directory stays untouched.
        foreign = self.root / "foreign"
        foreign.mkdir(mode=0o700)
        (foreign / "notes").write_text("mine")
        self.invoke("--state", foreign, "jobs", code=125)
        self.assertEqual([p.name for p in foreign.iterdir()], ["notes"])
        process = subprocess.Popen(
            [BIN, "run", "-w", self.work, "--state", self.state, "--"]
            + ["sh", "-c", "touch ready; exec sleep 20"],
            cwd=self.root,
            env=self.environ,
        )
        try:
            for _ in range(100):
                if (self.work / "ready").exists():
                    break
                time.sleep(0.03)
            # NFS forwards a lock on a file opened for writing. It keeps a lock on a
            # directory to one node, where another node would not see it.
            with (self.state / "lock").open("r+") as lock:
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            # hpcbox 0.4.0 only looks at the directory.
            directory = os.open(self.state, os.O_RDONLY)
            self.addCleanup(os.close, directory)
            with self.assertRaises(BlockingIOError):
                fcntl.flock(directory, fcntl.LOCK_EX | fcntl.LOCK_NB)
            busy = self.session("true", "--state", self.state, code=125).stderr
            self.assertIn(f"is busy, last taken by pid {process.pid} on ", busy)
        finally:
            process.terminate()
            process.wait(timeout=5)
        self.session("true", "--state", self.state)
        (self.state / "lock").rename(self.root / "lock")
        (self.state / "lock").symlink_to(self.root / "lock")
        err = self.session("true", "--state", self.state, code=125).stderr
        self.assertIn("cannot lock state", err)
        (self.state / "lock").unlink()
        os.link(self.root / "lock", self.state / "lock")
        err = self.session("true", "--state", self.state, code=125).stderr
        self.assertIn("invalid lock file", err)

    def test_parallel_first_starts(self):
        for i in range(10):
            command = [BIN, "run", "-w", self.work, "--state", self.root / f"state{i}", "--", "true"]
            starts = [
                subprocess.Popen(
                    command, cwd=self.root, env=self.environ, stderr=subprocess.PIPE, text=True
                )
                for _ in range(6)
            ]
            errors = [(p.communicate(timeout=20)[1], p.returncode) for p in starts]
            self.assertIn(("", 0), errors)
            for err, code in errors:
                self.assertTrue(code == 0 or (code == 125 and "is busy" in err), (err, code))

    def test_missing_ledger_is_not_replaced(self):
        opts = self.scheduler("hold")
        ledger = self.state / "slurm.json"
        self.session("true", *opts)
        # A first start that was interrupted leaves no ledger, and no job either.
        ledger.unlink()
        self.session("hpcbox submit -- true", *opts)
        ledger.rename(self.root / "saved")
        self.assertIn("ledger is missing", self.session("true", *opts, code=125).stderr)
        (self.root / "saved").rename(ledger)
        self.assertEqual(self.manage("status", "1")["job"]["slurm_id"], 7001)

    def policy(self, text):
        self.config.write_text(text)
        return self.config

    def test_api(self):
        received = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                received.append(
                    (self.path, self.headers, self.rfile.read(int(self.headers["content-length"])))
                )
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Set-Cookie", "private")
                self.end_headers()
                self.wfile.write(b"data: one\n\ndata: two\n\n")

        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                self.policy(
                    f"""[[api]]
port=8100
origin="http://127.0.0.1:{server.server_port}"
paths=["/v1/chat/completions"]
key_env="TEST_CREDENTIAL"
max_requests=1
"""
                )
                self.session(
                    r"""
python3 - <<'PY'
import http.client, os
assert 'TEST_CREDENTIAL' not in os.environ
def query(path, status, method='POST'):
    c = http.client.HTTPConnection('127.0.0.1', 8100, timeout=5)
    c.request(method, path, b'{}', {'Authorization':'Bearer dummy', 'Cookie':'private', 'Host':'untrusted'})
    r = c.getresponse()
    assert r.status == status, (r.status, r.read())
    assert 'Set-Cookie' not in r.headers
    return r.read()
query('/other',403)
query('/v1/chat/completions?redirect=yes',403)
query('/v1/chat/completions',403,'DELETE')
assert query('/v1/chat/completions',200)==b'data: one\n\ndata: two\n\n'
query('/v1/chat/completions',429)
PY
""",
                    "-c",
                    self.config,
                )
            finally:
                server.shutdown()
                thread.join(timeout=3)
        self.assertEqual(len(received), 1)
        path, headers, body = received[0]
        self.assertEqual(path, "/v1/chat/completions")
        self.assertEqual(body, b"{}")
        self.assertEqual(headers["Authorization"], "Bearer host-test-secret")
        self.assertNotIn("Cookie", headers)
        self.assertNotIn("untrusted", headers["Host"])

    def scheduler(self, mode, **policy):
        for exe in ["sbatch", "squeue", "sacct", "scancel", "srun"]:
            stub = self.bin / exe
            shutil.copyfile(Path(__file__).with_name("fake_slurm.py"), stub)
            stub.chmod(0o700)
        (self.bin / "mode").write_text(mode)
        self.policy(
            f"""[slurm]
bin_dir='{self.bin}'
partition='cpu'
gpu_partition='gpu'
account='test'
comment='approved'
"""
            + "".join(f"{k}={v}\n" for k, v in policy.items())
        )
        return ["-c", self.config, "--state", self.state]

    def manage(self, *operation):
        return json.loads(self.invoke("--state", self.state, *operation).stdout)

    def test_batch_worker(self):
        opts = self.scheduler("execute")
        batch = self.work / "job.sh"
        batch.write_text(
            """#!/bin/bash
#SBATCH --nodes=98
#SBATCH --partition=other
set -eu
test "$PWD" = /work
test -z "$(printenv EXPORTED TEST_CREDENTIAL || :)"
test ! -f "$HOME/agent-only"
test ! -e /run/hpcbox/slurm.sock
test ! -e /run/munge
test ! -e /box/init-private
test "$SLURM_CPUS_PER_TASK" = 2
echo ok > worker-result
echo "job $SLURM_JOB_ID"
"""
        )
        out = self.session(
            'touch "$HOME/agent-only"; hpcbox submit --cpus 2 --minutes 4 --script job.sh',
            *opts,
            "--env",
            "EXPORTED",
        )
        reply = json.loads(out.stdout)
        self.assertEqual(reply["ticket"], 1)
        self.assertEqual(reply["ignored_sbatch_options"], ["--nodes=98", "--partition=other"])
        info = self.manage("status", "1")["job"]
        self.assertEqual(info["state"], "COMPLETED", self.manage("logs", "1", "--stderr"))
        self.assertEqual(self.manage("logs", "1")["text"], "job 7001\n")
        self.assertEqual((self.work / "worker-result").read_text(), "ok\n")
        self.assertEqual(info["elapsed_secs"], 13)
        self.assertEqual(info["exit_code"], "0:0")
        self.assertEqual(self.manage("wait", "1")["job"]["state"], "COMPLETED")
        call = json.loads((self.bin / "calls").read_text().splitlines()[0])
        self.assertIn("--partition=cpu", call)
        self.assertIn("--account=test", call)
        self.assertNotIn("--nodes=98", call)
        self.assertNotIn("other", " ".join(call))
        self.session("hpcbox submit -- sh -c 'printf \"%s\" \"$1\"' sh 'arg with spaces; *'", *opts)
        self.assertEqual(self.manage("logs", "2")["text"], "arg with spaces; *")

    def test_sizes_from_script(self):
        opts = self.scheduler("hold", max_gpus=1, max_cpus=16, max_mem_mb=65536, max_minutes=480)
        header = "#!/bin/bash\n#SBATCH --cpus-per-task=16 --mem=64G\n#SBATCH --time=08:00:00\n"
        script = self.work / "job.sh"
        script.write_text(header + "#SBATCH --gres=gpu:1\n#SBATCH --output=log\ntrue\n")
        reply = json.loads(self.session("hpcbox submit --script job.sh", *opts).stdout)
        self.assertEqual(
            reply["resources"], dict(nodes=1, cpus=16, mem_mb=65536, minutes=480, gpus=1)
        )
        self.assertEqual(reply["ignored_sbatch_options"], ["--output=log"])
        call = json.loads((self.bin / "calls").read_text().splitlines()[0])
        for opt in ("--cpus-per-task=16", "--mem=65536M", "--time=480", "--gres=gpu:1"):
            self.assertIn(opt, call)
        self.manage("cancel", "1")
        # The policy judges a script's sizes like any others, and a refusal costs no ticket.
        script.write_text(header.replace("64G", "65G") + "true\n")
        err = self.session("hpcbox submit --script job.sh", *opts, code=125).stderr
        self.assertIn("memory request exceeds policy", err)
        script.write_text(header + "#SBATCH --array=0-3\ntrue\n")
        err = self.session("hpcbox submit --script job.sh", *opts, code=125).stderr
        self.assertIn("asks for --array=0-3", err)
        self.assertEqual(len(self.manage("jobs")["jobs"]), 1)

    def test_memory_follows_the_cpus(self):
        opts = self.scheduler(
            "hold", max_active=3, max_nodes=3, max_cpus=16, max_mem_mb=50000, mem_per_cpu_mb=4000
        )
        (self.work / "job.sh").write_text("#SBATCH --cpus-per-task=8\ntrue\n")
        out = self.session(
            """
hpcbox submit --script job.sh
hpcbox submit --cpus 16 -- true
hpcbox submit --nodes 3 --cpus 15 -- true
""",
            *opts,
        ).stdout
        memory = [json.loads(line)["resources"]["mem_mb"] for line in out.splitlines()]
        # The policy's maximum caps the share, and every node gets the same.
        self.assertEqual(memory, [32000, 50000, 49998])

    def test_job_environment(self):
        opts = self.scheduler("execute", max_nodes=2)
        profile = self.root / "profile.toml"
        text = 'job_env=["CACHE", "RANK"]\n[env]\nCACHE="/work/a b"\nRANK="9"\nAGENT="1"\n'
        profile.write_text(text)
        opts += ["-c", profile, "--env", "EXPORTED"]
        show = "sh -c 'echo \"$CACHE,$AGENT,$EXPORTED,$RANK\"'"
        self.session(f"hpcbox submit -- {show}; {show} > agent", *opts)
        self.assertEqual((self.work / "agent").read_text(), "/work/a b,1,shared,9\n")
        self.assertEqual(self.manage("logs", "1")["text"], "/work/a b,,,9\n")
        # The scheduler's own values win, and a task's record holds nothing else.
        self.session(f"hpcbox submit --nodes 2 --cpus 2 -- {show}", *opts)
        lines = self.manage("logs", "2")["text"].splitlines()
        self.assertEqual(sorted(lines), ["/work/a b,,,0", "/work/a b,,,1"])
        self.assertNotIn("CACHE", (self.state / "2/task-0.json").read_text())
        profile.write_text(text.replace("a b", "c"))
        self.assertIn("job_env", self.session("true", *opts, code=125).stderr)

    def test_distributed_step(self):
        opts = self.scheduler("execute", max_nodes=2)
        (self.work / "step.sh").write_text(
            """set -eu
#SBATCH --ntasks-per-node=20
test "$SLURM_JOB_NUM_NODES" = 2
test "$WORLD_SIZE" = 2
test "$RANK" = "$SLURM_PROCID"
test "$RANK" = "$SLURM_NODEID"
test "$SLURMD_NODENAME" = "node$RANK"
test "$LOCAL_RANK" = 0
test "$SLURM_CPUS_PER_TASK" = 2
test "$SLURM_MEM_PER_NODE" = 2048
test ! -e /run/munge
test ! -e /run/hpcbox/slurm.sock
test -z "$(grep ':' /proc/net/dev | grep -v 'lo:' || :)"
echo "$RANK" > "$HOME/own"
echo "$RANK" > "rank-$RANK"
echo "finished $RANK"
"""
        )
        self.session("hpcbox submit --nodes 2 --cpus 4 --mem-mb 4096 --script step.sh", *opts)
        info = self.manage("status", "1")["job"]
        self.assertEqual(info["state"], "COMPLETED", self.manage("logs", "1", "--stderr"))
        self.assertEqual(info["resources"]["nodes"], 2)
        for rank in (0, 1):
            step = self.state / "1"
            self.assertEqual((step / f"home-{rank}/own").read_text().strip(), str(rank))
            self.assertEqual((self.work / f"rank-{rank}").read_text().strip(), str(rank))
            self.assertEqual(
                json.loads((step / f"task-{rank}.json").read_text())["RANK"], str(rank)
            )
        calls = [json.loads(row) for row in (self.bin / "calls").read_text().splitlines()]
        self.assertEqual([c[0] for c in calls[:2]], ["sbatch", "srun"])
        for c in calls[:2]:
            self.assertIn("--ntasks-per-node=1", c)
            self.assertNotIn("--ntasks-per-node=20", c)
            self.assertNotIn("step.sh", " ".join(c))
        self.session("""hpcbox submit --nodes 2 --cpus 2 -- sh -c 'test "$RANK" = 0'""", *opts)
        self.assertEqual(self.manage("status", "2")["job"]["state"], "FAILED")

    def test_distributed_limits_and_command(self):
        opts = self.scheduler(
            "hold",
            max_nodes=2,
            max_gpus=2,
            max_cpus=4,
            max_mem_mb=16384,
            max_active=2,
            allowed_argv='["/bin/true"]',
            gpu_minutes=10,
        )
        (self.work / "rejected.sh").write_text("/bin/true")
        cmd = "hpcbox submit --nodes 2 --cpus 4 --mem-mb 16384 --gpus 2 --minutes 5"
        for invalid in (
            cmd.replace("nodes 2", "nodes 0"),
            cmd.replace("nodes 2", "nodes 3"),
            cmd.replace("cpus 4", "cpus 3"),
            cmd.replace("16384", "16383"),
            cmd.replace("gpus 2", "gpus 1"),
            cmd.replace("minutes 5", "minutes 6"),
        ):
            self.session(invalid + " -- /bin/true", *opts, code=125)
        for bad in (" --script rejected.sh", " -- /bin/false", " -- /bin/true extra"):
            self.assertIn("allowed_argv", self.session(cmd + bad, *opts, code=125).stderr)
        self.assertFalse((self.bin / "calls").exists())
        self.session(cmd + " -- /bin/true", *opts)
        call = json.loads((self.bin / "calls").read_text().splitlines()[0])
        for opt in ("--nodes=2", "--ntasks=2", "--gres=gpu:1", "--mem=8192M", "--cpus-per-task=2"):
            self.assertIn(opt, call)
        self.assertIn(
            "GPU concurrency", self.session(cmd + " -- /bin/true", *opts, code=125).stderr
        )
        self.assertEqual(self.manage("jobs")["gpu_seconds_used_or_reserved"], 600)

    def test_single_node_default_and_legacy_tickets(self):
        opts = self.scheduler("hold")
        self.session("hpcbox submit --nodes 2 --cpus 2 -- true", *opts, code=125)
        self.session("hpcbox submit -- true", *opts)
        path = self.state / "slurm.json"
        record = json.loads(path.read_text())
        del record["policy"]["max_nodes"]
        del record["policy"]["allowed_argv"]
        del record["env"]
        del record["tickets"][0]["reason"]
        del record["tickets"][0]["resources"]["nodes"]
        path.write_text(json.dumps(record))
        self.assertEqual(self.manage("status", "1")["job"]["resources"]["nodes"], 1)

    def test_policy_and_concurrency(self):
        opts = self.scheduler("hold", max_gpus=1, max_active=4, max_jobs=4, gpu_minutes=20)
        out = self.session(
            """
! hpcbox submit --cpus 0 -- true
! hpcbox submit --mem-mb 0 -- true
! hpcbox submit --minutes 0 -- true
! hpcbox submit --minutes 100 -- true
! hpcbox submit --gpus 2 -- true
! hpcbox submit --minutes 21 --gpus 1 -- true
! hpcbox cancel 7001
for n in 1 2 3 4; do hpcbox submit --minutes 10 --gpus 1 -- true & done
wait
""",
            *opts,
        )
        self.assertEqual(len(out.stdout.splitlines()), 1, out)
        self.assertEqual(out.stderr.count("GPU concurrency"), 4, out)
        data = self.manage("jobs")
        self.assertEqual(len(data["jobs"]), 1)
        self.assertEqual(data["gpu_seconds_used_or_reserved"], 600)
        self.assertEqual(data["jobs"][0]["state"], "PENDING")
        self.invoke("--state", self.state, "wait", "1", "--timeout", "0", code=124)
        self.assertIn("--partition=gpu", (self.bin / "calls").read_text())
        self.session("hpcbox cancel 7001", *opts, code=125)
        self.session("hpcbox submit --gpus 1 -- true", *opts, code=125)
        self.assertTrue(self.manage("cancel", "1")["cancel_requested"])
        self.assertEqual(self.manage("jobs")["gpu_seconds_used_or_reserved"], 0)
        self.assertIn("already finished", self.session("hpcbox cancel 1", *opts, code=125).stderr)
        self.session("hpcbox submit --gpus 1 -- true", *opts)
        self.config.write_text(self.config.read_text().replace("max_gpus=1", "max_gpus=2"))
        self.assertIn("policy", self.session("true", *opts, code=125).stderr)

    def test_uncertain_and_accounting(self):
        opts = self.scheduler("lost", max_gpus=1, max_active=2, gpu_minutes=12)
        out = self.session("hpcbox submit --gpus 1 --minutes 10 -- true", *opts, code=125)
        self.assertIn("unconfirmed", out.stderr)
        (self.bin / "mode").write_text("outage")
        self.assertTrue(self.manage("jobs")["poll_failed"])
        self.session("hpcbox submit --gpus 1 --minutes 2 -- true", *opts, code=125)
        (self.bin / "mode").write_text("hold")
        self.assertEqual(self.manage("status", "1")["job"]["slurm_id"], 7001)
        queue = self.bin / "queue.json"
        records = json.loads(queue.read_text())
        records["7001"].update(state="COMPLETED", elapsed=125)
        queue.write_text(json.dumps(records))
        (self.bin / "mode").write_text("accounting-down")
        stale = self.manage("jobs")
        self.assertTrue(stale["poll_failed"])
        self.assertEqual(stale["gpu_seconds_used_or_reserved"], 600)
        (self.bin / "mode").write_text("hold")
        self.assertEqual(self.manage("jobs")["gpu_seconds_used_or_reserved"], 125)
        self.session("hpcbox submit --gpus 1 --minutes 10 -- true", *opts, code=125)
        self.session("hpcbox submit --gpus 1 --minutes 9 -- true", *opts)
        self.assertEqual(self.manage("jobs")["gpu_seconds_used_or_reserved"], 665)

    def test_refused_job_frees_its_slot(self):
        opts = self.scheduler("reject", max_gpus=1, gpu_minutes=10)
        # A wrapper around squeue may name a cluster.
        (self.bin / "cluster").touch()
        submit = "hpcbox submit --gpus 1 -- true"
        reasons = "Invalid qos specification", "Requested node configuration is not available"
        refused = self.session(submit, *opts, code=125).stderr
        self.assertIn("ticket 1: Slurm did not accept this job: " + reasons[0], refused)
        (self.bin / "mode").write_text("recorded")
        refused = self.session(submit, *opts, code=125).stderr
        self.assertIn("ticket 2: Slurm did not accept this job: " + reasons[1], refused)
        # A site's own message can name users and accounts. Only the host sees it.
        (self.bin / "mode").write_text("filter")
        refused = self.session(submit + " 2> seen", *opts, code=125)
        self.assertIn("private-user", refused.stderr)
        seen = (self.work / "seen").read_text()
        self.assertIn("ticket 3: Slurm did not accept this job", seen)
        self.assertNotIn("private-user", seen)
        (self.bin / "mode").write_text("hold")
        self.session(submit, *opts)
        data = self.manage("jobs")
        self.assertEqual([j["slurm_id"] for j in data["jobs"]], [None, 7001, None, 7002])
        self.assertEqual([j["state"] for j in data["jobs"][:3]], ["REJECTED"] * 3)
        self.assertEqual(tuple(j["reason"] for j in data["jobs"][:2]), reasons)
        self.assertEqual(data["gpu_seconds_used_or_reserved"], 600)
        self.invoke("--state", self.state, "wait", "1", code=1)
        self.assertNotIn("private-user", (self.state / "slurm.json").read_text())

    def test_unstartable_sbatch_frees_its_slot(self):
        opts = self.scheduler("hold")
        (self.bin / "sbatch").chmod(0o600)
        err = self.session("hpcbox submit -- true", *opts, code=125).stderr
        self.assertIn("ticket 1: Slurm did not accept this job: sbatch could not be started", err)
        (self.bin / "sbatch").chmod(0o700)
        self.session("hpcbox submit -- true", *opts)

    def test_doubtful_refusal_keeps_its_slot(self):
        # The answer was lost, overwritten or never printed, sbatch or its connection was
        # cut off, the queue cannot be read, or it has the job after all.
        lost = ["unclear", "rewritten", "silent", "signal", "killed", "disconnected"]
        for mode in lost + ["reject-outage", "contradict"]:
            with self.subTest(mode=mode):
                self.state = self.root / ("state-" + mode)
                opts = self.scheduler(mode, max_gpus=1)
                err = self.session("hpcbox submit --gpus 1 -- true", *opts, code=125).stderr
                self.assertIn("submission unconfirmed, reservation retained", err)
                (self.bin / "mode").write_text("hold")
                again = self.session("hpcbox submit -- true", *opts, code=125).stderr
                self.assertIn("active job limit", again)
                data = self.manage("jobs")
                self.assertEqual(data["gpu_seconds_used_or_reserved"], 600)
                found = data["jobs"][0]["slurm_id"]
                self.assertEqual(found, 7001 if mode == "contradict" else None)

    def test_job_that_ran_is_never_refused(self):
        opts = self.scheduler("hook", max_gpus=1)
        err = self.session("hpcbox submit --gpus 1 -- true", *opts, code=125).stderr
        self.assertIn("submission unconfirmed", err)
        (self.bin / "mode").write_text("hold")
        data = self.manage("jobs")
        self.assertEqual(data["jobs"][0]["state"], "COMPLETED")
        self.assertEqual(data["gpu_seconds_used_or_reserved"], 9)

    def test_confirm_rejection(self):
        opts = self.scheduler("unclear", max_gpus=1, max_jobs=2)
        self.session("hpcbox submit --gpus 1 -- true", *opts, code=125)
        self.session("hpcbox confirm-rejection 1 --verified-no-job", *opts, code=125)
        self.assertEqual(self.manage("jobs")["gpu_seconds_used_or_reserved"], 600)
        (self.bin / "mode").write_text("outage")
        self.invoke("confirm-rejection", "--state", self.state, "1", "--verified-no-job", code=125)
        (self.bin / "mode").write_text("hold")
        self.manage("confirm-rejection", "1", "--verified-no-job")
        self.assertEqual(self.manage("jobs")["gpu_seconds_used_or_reserved"], 0)
        self.session("hpcbox submit --gpus 1 -- true", *opts)
        self.invoke("confirm-rejection", "--state", self.state, "2", "--verified-no-job", code=125)
        self.assertEqual(self.manage("jobs")["gpu_seconds_used_or_reserved"], 600)
        self.assertIn("lifetime", self.session("hpcbox submit -- true", *opts, code=125).stderr)

    def test_completed_before_recovery(self):
        opts = self.scheduler("lost", max_gpus=1, gpu_minutes=10)
        self.session("hpcbox submit --gpus 1 -- true", *opts, code=125)
        queue = self.bin / "queue.json"
        records = json.loads(queue.read_text())
        records["7001"].update(state="FAILED", elapsed=12, code="1:0")
        queue.write_text(json.dumps(records))
        p = self.invoke("--state", self.state, "wait", "1", "--timeout", "1", code=1)
        self.assertEqual(json.loads(p.stdout)["job"]["slurm_id"], 7001)
        self.assertEqual(self.manage("jobs")["gpu_seconds_used_or_reserved"], 12)

    def test_worker_proxy(self):
        received = []

        class Endpoint(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                received.append((self.path, self.headers.get("x-api-key")))
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"worker-response")

        key = self.root / "worker-key"
        key.write_text("dummy-worker-secret\n")
        key.chmod(0o644)
        opts = self.scheduler("execute")
        with ThreadingHTTPServer(("127.0.0.1", 0), Endpoint) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                with self.config.open("a") as f:
                    f.write(
                        f"""
[[slurm.api]]
origin='http://127.0.0.1:{server.server_port}'
port=8999
paths=['/lookup']
auth='x-api-key'
key_file='{key}'
"""
                    )
                self.assertIn("0600", self.session("true", *opts, code=125).stderr)
                key.chmod(0o600)
                guest = self.work / "script.sh"
                guest.write_text(
                    f"""set -eu
test ! -e {key}
test ! -e /tools/true
test ! -e /run/hpcbox/slurm.sock
curl -sf http://127.0.0.1:8999/lookup
"""
                )
                self.session(
                    "test -x /tools/true; test ! -e /run/hpcbox/api-8999.sock; hpcbox submit --script script.sh",
                    *opts,
                    "--tool",
                    "/usr/bin/true",
                )
                info = self.manage("status", "1")["job"]
                self.assertEqual(info["state"], "COMPLETED", self.manage("logs", "1", "--stderr"))
                self.assertEqual(self.manage("logs", "1")["text"], "worker-response")
                for doc in self.state.rglob("*.json"):
                    self.assertNotIn("dummy-worker-secret", doc.read_text())
                self.assertEqual(received, [("/lookup", "dummy-worker-secret")])
            finally:
                server.shutdown()
                thread.join(timeout=3)


if __name__ == "__main__":
    unittest.main(verbosity=2)
