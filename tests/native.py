"""Offline tests of native agent isolation and refresh. Optional installed CLI startup probe."""

import base64
from concurrent.futures import ThreadPoolExecutor
import fcntl
import json
import os
from pathlib import Path
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest


BIN = Path(sys.argv.pop(1) if len(sys.argv) > 1 else "target/debug/hpcbox").resolve(strict=True)
EMAIL = "slot+five@example.invalid"
SECRET = "native-fixture-secret"
SLOT = ["--cswap", "5"]

# Both the tool sandbox and the simulated Slurm worker execute this through the real binary.
PROBE = r"""
import os, socket, sys
from pathlib import Path

assert Path.cwd() == Path("/work")
assert not any(key.startswith(("CLAUDE_", "OPENAI_", "CODEX_", "ANTHROPIC_"))
               or "API_KEY" in key for key in os.environ)
for name in ("/login", "/tools/codex", "/tools/claude", "/run/hpcbox/mcp.sock"):
    assert not Path(name).exists(), name
for name in (".codex", ".claude", ".agents", ".claude.json", "controller-only"):
    assert not (Path.home() / name).exists(), name
assert [name for _, name in socket.if_nameindex()] == ["lo"]
if sys.argv[1] == "worker":
    assert os.environ["SLURM_JOB_ID"] == "7001"
    assert not Path("/run/hpcbox/slurm.sock").exists()
print("isolated", sys.argv[1])
"""

# Install this as /tools/codex and /tools/claude. No vendor CLI or network calls.
CLIENT = r"""#!/usr/bin/python3 -I
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import time

home = Path.home()
args = sys.argv[1:]
codex = Path(sys.argv[0]).name == "codex"
assert not any(k in os.environ for k in (
    "OPENAI_API_KEY", "CODEX_API_KEY", "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_BASE_URL", "OPENAI_BASE_URL",
))
assert not Path("/work/probe.py").exists()
for name in (".agents", "CLAUDE.md", "AGENTS.md", "controller-only"):
    assert not (home / name).exists()
for client in (".codex", ".claude"):
    assert not (home / client / "skills" / "personal").exists()
    for name in ("settings.json", "config.toml", "CLAUDE.md", "AGENTS.md"):
        path = home / client / name
        if path.is_file():
            assert "my-personal-setting" not in path.read_text()
if codex:
    auth = (home / ".codex/auth.json").resolve(strict=True)
    assert auth == Path("/login/auth.json")
else:
    auth = Path(os.environ["CLAUDE_SECURESTORAGE_CONFIG_DIR"]) / ".credentials.json"
    assert auth == Path("/login/claude/.credentials.json")
login = json.loads(auth.read_text())
assert "mcpOAuth" not in login
grant = login["tokens"]["refresh_token"] if codex else login["claudeAiOauth"]["refreshToken"]
if os.access(auth, os.W_OK):
    assert grant and grant.endswith("-refresh")
elif codex:
    assert grant == ""
else:
    assert grant is None
if args[:2] in (["login", "status"], ["auth", "status"]):
    assert [name for _, name in socket.if_nameindex()] == ["lo"]
    assert not Path("/run/hpcbox/mcp.sock").exists()
if args == ["login", "status"]:
    assert codex
    print("Logged in using ChatGPT", file=sys.stderr)
    sys.exit(0)
if args[:2] == ["auth", "status"]:
    assert not codex and "--json" in args
    print(json.dumps(dict(loggedIn=True, authMethod="claude.ai", email="slot+five@example.invalid",
                          orgId="private-organization", subscriptionType="max")))
    sys.exit(0)

if codex:
    assert "exec" in args and "--ephemeral" in args
    config = (home / ".codex/config.toml").read_text()
    for line in ('command = "/box/bin/hpcbox"', 'args = ["__connect"]', 'plugins = false',
                 'hooks = false', 'shell_tool = false', '"/login" = "deny"'):
        assert line in config, line
else:
    for flag in ("--restricted", "--disable-slash-commands", "--strict-mcp-config",
                 "--no-session-persistence"):
        assert flag in args, flag
    assert os.environ["ENABLE_CLAUDEAI_MCP_SERVERS"] == "false"
    assert os.environ["CLAUDE_CODE_DISABLE_AUTO_MEMORY"] == "1"
    assert args[args.index("--tools") + 1] == ""
    servers = json.loads(args[args.index("--mcp-config") + 1])["mcpServers"]
    assert list(servers) == ["hpcbox"]
    assert servers["hpcbox"]["command"] == "/box/bin/hpcbox"
    assert servers["hpcbox"]["args"] == ["__connect"]
(home / "controller-only").touch()
prompt = next((a for a in args if a.startswith("exercise-")), None) or sys.stdin.read().strip()
case = prompt.removeprefix("exercise-")
token = login["tokens"]["access_token"] if codex else login["claudeAiOauth"]["accessToken"]
if case.startswith("slot-"):
    assert not codex and token == "native-fixture-secret-5"
    case = case.removeprefix("slot-")
else:
    assert token == "native-fixture-secret-1"
if case == "shell":
    assert "--model=stub-native-model" in args
    assert ("--json" if codex else "stream-json") in args

if case in ("rotate", "timeout", "corrupt", "conflict", "grant-only", "metadata"):
    assert os.access(auth, os.W_OK)
    if case == "conflict":
        print("staged", flush=True)
        assert sys.stdin.readline().strip() == "continue"
    if codex:
        assert "agent_identity" not in login
        login["agent_identity"] = "client-local"
        if case != "metadata":
            login["tokens"]["refresh_token"] = token+"-new-refresh"
            login["last_refresh"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
            if case == "grant-only":
                auth = home / ".codex/auth.json"  # atomic rename replaces the link itself
            else:
                login["tokens"]["access_token"] = token+"-new"
    else:
        for lock in (auth.parent / ".oauth_refresh.lock", auth.parent.with_suffix(".lock")):
            lock.mkdir()
            lock.rmdir()
        login["claudeAiOauth"].update(accessToken=token+"-new", refreshToken=token+"-new-refresh")
        login["claudeAiOauth"]["expiresAt"] += 3600000
    new = auth.parent / "rotating"
    new.write_text("{}" if case == "corrupt" else json.dumps(login))
    new.chmod(0o600)
    new.replace(auth)
    if case == "timeout":
        time.sleep(30)
else:
    assert not os.access(auth, os.W_OK)
    assert case in ("shell", "slurm")
    with subprocess.Popen(["/box/bin/hpcbox", "__connect"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as server:
        def rpc(method, **params):
            print(json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)),
                  file=server.stdin, flush=True)
            if not select.select([server.stdout], [], [], 8)[0]:
                server.kill()
                raise RuntimeError(f"no MCP response for {method} {params}")
            reply = json.loads(server.stdout.readline())
            assert reply["id"] == 1 and "error" not in reply, reply
            return reply["result"]

        def tool(name, **arguments):
            result = rpc("tools/call", name=name, arguments=arguments)
            assert not result.get("isError"), result
            return json.loads(result["content"][0]["text"])

        rpc("initialize", protocolVersion="2025-06-18", capabilities={},
            clientInfo=dict(name="test", version="1"))
        names = {t["name"] for t in rpc("tools/list")["tools"]}
        assert names == ({"shell", "hpcbox"} if case == "slurm" else {"shell"}), names
        shell = tool("shell", command="/usr/bin/python3 -I -B /work/probe.py shell")
        assert shell["exit_code"] == 0 and shell["output"].strip() == "isolated shell", shell
        if case == "slurm":
            assert not tool("hpcbox", action="jobs")["jobs"]
            result = tool("hpcbox", action="submit", minutes=1,
                          argv=["/usr/bin/python3", "-I", "-B", "/work/probe.py", "worker"])
            assert result["ticket"] == 1 and result["slurm_id"] == 7001, result
            state = tool("hpcbox", action="wait", ticket=1, timeout=10)
            assert state["job"]["state"] == "COMPLETED" and not state["timed_out"], state
            assert tool("hpcbox", action="logs", ticket=1)["text"] == "isolated worker\n"
        server.stdin.close()
        assert server.wait(timeout=5) == 0
print("passed", case)
"""


def write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data))
    path.chmod(0o600)


def claude_login(number):
    return dict(
        mcpOAuth={"other": "unrelated-client-secret"},
        claudeAiOauth=dict(
            accessToken=f"{SECRET}-{number}",
            refreshToken=f"{SECRET}-{number}-refresh",
            subscriptionType="max",
            expiresAt=int(time.time() * 1000) + 3600000,
            scopes=["user:inference", "user:profile"],
        ),
    )


class Native(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory(
            prefix="hb-native-", dir=os.getenv("HPCBOX_TEST_ROOT", "/tmp")
        )
        self.addCleanup(root.cleanup)
        self.root = Path(root.name).resolve()
        self.work = self.root / "work"
        self.work.mkdir()
        (self.work / "probe.py").write_text(PROBE)
        self.state = self.root / "state"
        self.home = self.root / "host"
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.env = dict(
            HOME=str(self.home),
            PATH=f"{self.bin}:/usr/bin:/bin",
            OPENAI_API_KEY=SECRET,
            CODEX_API_KEY=SECRET,
            ANTHROPIC_API_KEY=SECRET,
            CLAUDE_CODE_OAUTH_TOKEN=SECRET,
            ANTHROPIC_BASE_URL="https://example.invalid",
        )
        for client in ("codex", "claude"):
            stub = self.bin / client
            stub.write_text(CLIENT)
            stub.chmod(0o700)
        self.codex = self.home / ".codex/auth.json"
        write(
            self.codex,
            dict(
                auth_mode="chatgpt",
                OPENAI_API_KEY=None,
                tokens=dict(
                    access_token=SECRET + "-1",
                    refresh_token=SECRET + "-1-refresh",
                    id_token=SECRET + "-id",
                    account_id="private-account",
                ),
                last_refresh=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 3600)),
            ),
        )
        self.claude = self.home / ".claude/.credentials.json"
        write(self.claude, claude_login(1))
        cswap = self.home / ".local/share/claude-swap"
        (cswap / "credentials").mkdir(parents=True)
        self.sequence = cswap / "sequence.json"
        write(
            self.sequence,
            dict(
                activeAccountNumber=1,
                accounts={
                    "5": dict(
                        email=EMAIL,
                        organizationUuid="private-organization",
                        uuid="private-account",
                    )
                },
            ),
        )
        profile = cswap / "sessions/5-slot_five_example.invalid"
        self.slot = profile / ".credentials.json"
        write(self.slot, claude_login(5))
        write(
            profile / ".claude.json",
            dict(
                oauthAccount=dict(
                    emailAddress=EMAIL,
                    organizationUuid="private-organization",
                    accountUuid="private-account",
                )
            ),
        )
        for prefs in (self.codex.parent, self.claude.parent, profile):
            for name in (
                "skills/personal/SKILL.md",
                "settings.json",
                "config.toml",
                "CLAUDE.md",
                "AGENTS.md",
            ):
                write(prefs / name, "my-personal-setting")
        for directory in (
            self.home,
            self.bin,
            cswap,
            profile.parent,
            profile,
            self.codex.parent,
            self.claude.parent,
        ):
            directory.chmod(0o700)

    def invoke(self, client, *opts, case=None, code=0, detect=False):
        args = [BIN, "agent", client, "-w", self.work, *opts]
        if not detect:
            args += ["--client-bin", self.bin / client]
        if case:
            args += ["--", "exercise-" + case]
        p = subprocess.run(
            args,
            cwd=self.root,
            env=self.env,
            text=True,
            capture_output=True,
            stdin=subprocess.DEVNULL,
            timeout=35,
        )
        self.assertEqual(p.returncode, code, (p.stdout, p.stderr))
        for private in (
            SECRET,
            EMAIL,
            "slot_five_example.invalid",
            "private-account",
            "private-organization",
            "unrelated-client-secret",
        ):
            self.assertNotIn(private, p.stdout + p.stderr)
        if case and code == 0:
            self.assertIn("passed " + case.removeprefix("slot-"), p.stdout)
        return p

    def test_plan_and_login_check(self):
        for client, opts in (("codex", []), ("claude", SLOT)):
            with self.subTest(client=client):
                plan = self.invoke(client, *opts, "--plan", "--state", self.state, "--refresh")
                details = json.loads(plan.stdout)
                self.assertEqual(details["client"], client)
                self.assertEqual(details["cswap"], 5 if client == "claude" else None)
                self.assertTrue(details["refresh"])
                self.assertEqual(details["workspace_policy"]["network"], "none")
                self.assertFalse(self.state.exists())
                check = self.invoke(client, *opts, "--check", detect=True)
                self.assertEqual(
                    json.loads(check.stdout),
                    dict(
                        client=client,
                        offline=True,
                        login="claude.ai" if client == "claude" else "ChatGPT",
                    ),
                )

    def test_fresh_controller_on_state_reuse(self):
        for client, source in (("claude", self.claude), ("codex", self.codex)):
            with self.subTest(client=client):
                before = source.read_bytes(), source.stat().st_ino
                for _ in range(2):
                    self.invoke(
                        client,
                        "--state",
                        self.root / (client + "-state"),
                        "--json",
                        "--model",
                        "stub-native-model",
                        case="shell",
                    )
                self.assertEqual(before, (source.read_bytes(), source.stat().st_ino))

    def fake_scheduler(self):
        for cmd in ("sbatch", "squeue", "sacct", "scancel", "srun"):
            path = self.bin / cmd
            shutil.copyfile(Path(__file__).with_name("fake_slurm.py"), path)
            path.chmod(0o700)
        config = self.root / "slurm.toml"
        config.write_text(f"[slurm]\nbin_dir='{self.bin}'\nmax_jobs=1\nmax_minutes=1\n")
        return config

    def test_slurm(self):
        config = self.fake_scheduler()
        self.invoke("claude", *SLOT, "--state", self.state, "-c", config, case="slot-slurm")
        self.assertEqual((self.state / "1/stdout").read_text(), "isolated worker\n")
        for f in ("1/job.json", "view.json", "slurm.json"):
            text = (self.state / f).read_text()
            for private in (SECRET, "slot_five_example.invalid", ".credentials.json", "/login"):
                self.assertNotIn(private, text)

    def probe_installed(self):
        """Exercise the real tools up to their first offline inference attempt."""
        self.assertEqual([name for _, name in socket.if_nameindex()], ["lo"],
                         "run the startup probe in a new network namespace")
        # Codex parses a JSON claims object even for local startup.
        claims = json.dumps({
            "exp": int(time.time()) + 3600,
            "email": "fixture@example.invalid",
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "plus", "chatgpt_account_id": "private-account"
            },
        }).encode()
        dummy = "e30." + base64.urlsafe_b64encode(claims).decode().rstrip("=") + ".fixture"
        data = json.loads(self.codex.read_text())
        data["tokens"].update(access_token=dummy, id_token=dummy)
        write(self.codex, data)
        config = self.fake_scheduler()

        def launch(name):
            binary = shutil.which(name)
            self.assertIsNotNone(binary, f"standalone {name} required")
            args = [BIN, "agent", name, "-w", self.work, "--client-bin", Path(binary).resolve(),
                    "--json", "--refresh", "--timeout", "26", "-c", config,
                    "--state", self.root / (name + "-state")]
            if name == "claude":
                args += SLOT
            result = subprocess.run(
                [*args, "--", "Offline startup fixture."], env=self.env,
                stdin=subprocess.DEVNULL, capture_output=True, timeout=40, text=True,
            )
            self.assertNotEqual(result.returncode, 0, "offline inference unexpectedly succeeded")
            events = [json.loads(line) for line in result.stdout.splitlines() if line.strip()]
            if name == "codex":
                self.assertIn("turn.started", [event.get("type") for event in events], result.stderr)
                self.assertNotIn("Failed to create session", result.stderr)
            else:
                init = next((e for e in events if e.get("subtype") == "init"), None)
                self.assertIsNotNone(init, result.stderr)
                self.assertEqual(init["apiKeySource"], "none")
                self.assertEqual(init["skills"], [])
                self.assertEqual(init["slash_commands"], [])
                self.assertCountEqual(init["tools"], ["mcp__hpcbox__shell", "mcp__hpcbox__hpcbox"])
                self.assertEqual([(x["name"], x["status"]) for x in init["mcp_servers"]],
                                 [("hpcbox", "connected")])

        with ThreadPoolExecutor(max_workers=2) as pool:
            list(pool.map(launch, ("codex", "claude")))

    def test_cli_rotations(self):
        default = self.claude.read_bytes()
        sequence = self.sequence.read_bytes()
        for client, opts, src, case in (
            ("codex", [], self.codex, "rotate"),
            ("claude", SLOT, self.slot, "slot-rotate"),
        ):
            with self.subTest(client=client):
                self.invoke(client, *opts, "--refresh", case=case)
                self.assertIn("-new-refresh", src.read_text())
                self.assertEqual(src.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.sequence.read_bytes(), sequence)
        self.assertEqual(self.claude.read_bytes(), default)
        self.assertEqual(json.loads(self.slot.read_text())["mcpOAuth"], claude_login(5)["mcpOAuth"])

    def test_codex_projection_and_grant_rotation(self):
        original = json.loads(self.codex.read_text())
        original["agent_identity"] = "host-only"
        write(self.codex, original)
        before = self.codex.stat().st_ino
        self.invoke("codex", "--refresh", case="metadata")
        self.assertEqual(before, self.codex.stat().st_ino)
        self.invoke("codex", "--refresh", case="grant-only")
        updated = json.loads(self.codex.read_text())
        self.assertEqual(updated["agent_identity"], "host-only")
        self.assertEqual(updated["tokens"]["access_token"], original["tokens"]["access_token"])
        self.assertIn("-new-refresh", updated["tokens"]["refresh_token"])

    def test_cswap_identity_and_grant_lifetime(self):
        for name, value in (("accountUuid", "wrong"), ("organizationUuid", "wrong"),
                            ("refreshTokenExpiresAt", 1), ("scopes", [{"unrelated": True}])):
            with self.subTest(name=name):
                contents = claude_login(5)
                contents["claudeAiOauth"][name] = value
                write(self.slot, contents)
                self.invoke("claude", *SLOT, "--refresh", "--plan", code=125)

    def refreshing_client(self, case, timeout):
        args = [
            BIN,
            "agent",
            "claude",
            "-w",
            self.work,
            "--client-bin",
            self.bin / "claude",
            "--refresh",
            "--timeout",
            str(timeout),
            "--",
            "exercise-" + case,
        ]
        return subprocess.Popen(
            args,
            cwd=self.root,
            env=self.env,
            text=True,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

    def test_external_change_preserved(self):
        with self.refreshing_client("conflict", 15) as child:
            try:
                self.assertTrue(select.select([child.stdout], [], [], 8)[0])
                self.assertEqual(child.stdout.readline().strip(), "staged")
                changed = self.claude.with_name("updated")
                write(changed, claude_login(9))
                changed.replace(self.claude)
                out, err = child.communicate("continue\n", timeout=12)
                self.assertEqual(child.returncode, 125, (out, err))
                self.assertIn("host login changed", err)
                self.assertNotIn(SECRET, err + out)
                self.assertEqual(
                    json.loads(self.claude.read_text())["claudeAiOauth"]["accessToken"],
                    SECRET + "-9",
                )
            finally:
                if child.poll() is None:
                    child.terminate()
                    child.communicate(timeout=5)

    def test_timeout_after_rotation(self):
        # Verify the rotation reaches the host while the client is still running.
        with self.refreshing_client("timeout", 4) as child:
            try:
                deadline = time.monotonic() + 12
                while time.monotonic() < deadline and child.poll() is None:
                    if "-new-refresh" in self.claude.read_text():
                        break
                    time.sleep(0.05)
                self.assertIn("-new-refresh", self.claude.read_text())
                self.assertIsNone(child.poll())
                busy = self.invoke("claude", "--refresh", case="rotate", code=125)
                self.assertIn("in use", busy.stderr)
                # Another node sees a lock on a file, not one on the directory.
                with self.claude.with_name(".hpcbox.lock").open("r+") as lock:
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                out, err = child.communicate(timeout=10)
                self.assertEqual(child.returncode, 124, (out, err))
            finally:
                if child.poll() is None:
                    child.terminate()
                    child.communicate(timeout=5)
        self.assertIn("-new-refresh", self.claude.read_text())

    def test_invalid_rotation_preserves_original(self):
        before = self.codex.read_bytes()
        self.invoke("codex", "--refresh", case="corrupt", code=125)
        self.assertEqual(self.codex.read_bytes(), before)

    def test_login_directory_without_write_access(self):
        # Reading a login needs no lock file. Refreshing one does, and nobody else is to blame.
        self.addCleanup(self.claude.parent.chmod, 0o700)
        self.claude.parent.chmod(0o500)
        self.invoke("claude", "--json", "--model", "stub-native-model", case="shell")
        err = self.invoke("claude", "--refresh", case="rotate", code=125).stderr
        self.assertIn("cannot lock the login directory", err)
        # A lock file that is already there still counts.
        self.claude.parent.chmod(0o700)
        path = self.claude.with_name(".hpcbox.lock")
        with path.open("x") as lock:
            path.chmod(0o400)
            self.claude.parent.chmod(0o500)
            self.invoke("claude", "--check")
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assertIn("in use", self.invoke("claude", "--check", code=125).stderr)

    def test_refuse_conflicting_policies(self):
        for opts in (SLOT, ["--set", "OPENAI_API_KEY=override"], ["--env", "CODEX_API_KEY"]):
            with self.subTest(opts=opts):
                self.invoke("codex", "--plan", *opts, code=125)
        config = self.root / "conflict.toml"
        config.write_text("entrypoint=['/bin/bash']\n")
        self.invoke("claude", "--plan", "-c", config, code=125)
        config.write_text(
            "[[api]]\nport=8100\norigin='https://example.invalid'\n"
            "paths=['/v1/responses']\nkey_env='OPENAI_API_KEY'\n"
        )
        conflict = self.invoke("codex", "--plan", "-c", config, code=125)
        self.assertIn("API proxy", conflict.stderr)
        self.invoke("claude", "--plan", "--ro", f"{self.codex.parent}=/leak", code=125)
        self.invoke("claude", "--plan", "--ro", f"{self.bin}=/login", code=125)

    def test_refuse_invalid_source_or_no_grant(self):
        # Preserve a session for short runs when an otherwise valid login lacks refresh.
        for name, path, key, grant in (
            ("codex", self.codex, "tokens", "refresh_token"),
            ("claude", self.claude, "claudeAiOauth", "refreshToken"),
        ):
            with self.subTest(client=name):
                data = json.loads(path.read_text())
                del data[key][grant]
                write(path, data)
                self.invoke(name, "--check")
                self.invoke(name, "--refresh", "--plan", code=125)
                target = path.with_name("original")
                path.rename(target)
                path.symlink_to(target)
                self.invoke(name, "--plan", code=125)
                path.unlink()
                os.link(target, path)
                self.invoke(name, "--plan", code=125)

    def test_reject_unsafe_login(self):
        self.invoke("claude", "--cswap", "4", "--check", code=125)
        write(self.slot.parent / ".claude.json", {"oauthAccount": {"emailAddress": "other"}})
        self.invoke("claude", *SLOT, "--check", code=125)
        expired = claude_login(1)
        expired["claudeAiOauth"]["expiresAt"] = 1
        write(self.claude, expired)
        self.invoke("claude", "--check", code=125)
        self.invoke("claude", "--plan", "--refresh")
        write(self.claude, claude_login(1))
        self.claude.chmod(0o644)
        self.invoke("claude", "--check", code=125)
        write(self.codex, dict(auth_mode="apikey", OPENAI_API_KEY=SECRET))
        self.invoke("codex", "--check", code=125)


if __name__ == "__main__":
    if sys.argv[1:] == ["--startup"]:
        sys.argv[1:] = ["Native.probe_installed"]
    unittest.main()
