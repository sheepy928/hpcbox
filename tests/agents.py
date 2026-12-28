"""Drive installed CLIs through a real file read using only a scripted local model."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[1]
DUMMY = "fake-host-secret-for-local-testing"
TEXT = "sandbox_test_success"
PROBE = "sandbox_local_sample_08ce14"
PROMPT = "Read /work/sample.txt using a tool and report success."
CLIENTS = {
    "codex": (
        "https://api.openai.com",
        "OPENAI_API_KEY",
        ["exec", "--skip-git-repo-check", "-m", "gpt-5", PROMPT],
    ),
    "claude": ("https://api.anthropic.com", "HOST_ANTHROPIC_API_KEY", ["-p", PROMPT]),
    "opencode": ("http://127.0.0.1:8000", "LAB_API_KEY", ["run", PROMPT]),
}


def event(data, name=None):
    return (
        ("event: " + name + "\n" if name else "") + "data: " + json.dumps(data) + "\n\n"
    ).encode()


def responses(tool=None):
    msg = dict(
        type="message",
        id="msg_hb",
        role="assistant",
        status="completed",
        content=[dict(type="output_text", text=TEXT, annotations=[])],
    )
    if tool:
        msg = dict(
            type="function_call",
            id="fc_hb",
            call_id="call_hb",
            name=tool,
            status="completed",
            arguments=json.dumps(
                {"cmd" if tool == "exec_command" else "command": "cat /work/sample.txt"}
            ),
        )
    result = dict(
        id="resp_read" if tool else "resp_hb",
        object="response",
        model="gpt-5",
        status="completed",
        output=[msg],
        usage=dict(input_tokens=5, output_tokens=3, total_tokens=8),
    )
    if tool:
        items = [
            (
                "response.output_item.added",
                dict(output_index=0, item=dict(msg, arguments="", status="in_progress")),
            ),
            (
                "response.function_call_arguments.delta",
                dict(output_index=0, item_id=msg["id"], delta=msg["arguments"]),
            ),
            (
                "response.function_call_arguments.done",
                dict(output_index=0, item_id=msg["id"], arguments=msg["arguments"]),
            ),
        ]
    else:
        items = [
            (
                "response.output_item.added",
                dict(output_index=0, item=dict(msg, content=[], status="in_progress")),
            ),
            (
                "response.output_text.delta",
                dict(item_id=msg["id"], output_index=0, content_index=0, delta=TEXT),
            ),
        ]
    for name, fields in [
        ("response.created", dict(response=dict(result, status="in_progress", output=[]))),
        *items,
        ("response.output_item.done", dict(output_index=0, item=msg)),
        ("response.completed", dict(response=result)),
    ]:
        yield event(dict(type=name, **fields), name)


def messages(model, tool):
    msg = dict(
        id="msg_hb",
        type="message",
        role="assistant",
        content=[],
        model=model,
        stop_reason=None,
        stop_sequence=None,
        usage=dict(input_tokens=5, output_tokens=0),
    )
    if tool:
        block = dict(type="tool_use", id="toolu_hb", name=tool, input={})
        delta = dict(
            type="input_json_delta", partial_json=json.dumps({"file_path": "/work/sample.txt"})
        )
    else:
        block = dict(type="text", text="")
        delta = dict(type="text_delta", text=TEXT)
    for name, fields in [
        ("message_start", dict(message=msg)),
        ("content_block_start", dict(index=0, content_block=block)),
        ("content_block_delta", dict(index=0, delta=delta)),
        ("content_block_stop", dict(index=0)),
        (
            "message_delta",
            dict(
                delta=dict(stop_reason="tool_use" if tool else "end_turn", stop_sequence=None),
                usage=dict(output_tokens=3),
            ),
        ),
        ("message_stop", {}),
    ]:
        yield event(dict(type=name, **fields), name)


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["content-length"])))
        if PROBE in json.dumps(data.get("input", data.get("messages", []))):
            self.server.saw_read = True
        names = {t.get("function", t).get("name") for t in data.get("tools", [])}
        tool = None
        if not self.server.requested_read and not self.server.saw_read:
            tool = next(
                (t for t in ("exec_command", "shell_command", "Read", "read") if t in names), None
            )
            self.server.requested_read = tool is not None
        auth = (
            self.headers.get("Authorization") == "Bearer " + DUMMY
            or self.headers.get("X-Api-Key") == DUMMY
        )
        self.server.calls.append((self.path, auth))
        model = data.get("model", "")
        kind = "text/event-stream"
        if self.path.startswith("/v1/responses"):
            body = b"".join(responses(tool))
        elif self.path.startswith("/v1/messages") and data.get("stream"):
            body = b"".join(messages(model, tool))
        elif self.path.startswith("/v1/messages"):
            kind = "application/json"
            body = json.dumps(
                dict(
                    id="msg_hb",
                    type="message",
                    role="assistant",
                    content=[
                        (
                            dict(
                                type="tool_use",
                                name=tool,
                                id="toolu_hb",
                                input={"file_path": "/work/sample.txt"},
                            )
                            if tool
                            else dict(type="text", text=TEXT)
                        )
                    ],
                    model=model,
                    stop_reason="tool_use" if tool else "end_turn",
                    usage=dict(input_tokens=5, output_tokens=3),
                )
            ).encode()
        elif self.path == "/v1/chat/completions":
            head = dict(id="completion", object="chat.completion.chunk", model=model, created=1)
            if tool:
                call = dict(
                    index=0,
                    id="call_hb",
                    type="function",
                    function=dict(
                        name=tool, arguments=json.dumps({"filePath": "/work/sample.txt"})
                    ),
                )
                delta = dict(role="assistant", tool_calls=[call])
            else:
                delta = dict(role="assistant", content=TEXT)
            body = (
                event(
                    dict(
                        head,
                        choices=[dict(index=0, delta=delta, finish_reason=None)],
                    )
                )
                + event(
                    dict(
                        head,
                        choices=[
                            dict(index=0, delta={}, finish_reason="tool_calls" if tool else "stop")
                        ],
                    )
                )
                + b"data: [DONE]\n\n"
            )
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def run(box, client, server):
    origin, key, args = CLIENTS[client]
    exe = shutil.which(client)
    if not exe:
        raise RuntimeError(f"{client} not installed")
    tools = ["--tool", exe]
    if client == "codex":
        # Some standalone versions need their own bwrap for nested shell commands.
        helper = Path(exe).resolve().parent.parent / "codex-resources/bwrap"
        if helper.is_file():
            tools.extend(["--tool", str(helper)])
    with tempfile.TemporaryDirectory(prefix="hbcli-", dir="/tmp") as tmp:
        root = Path(tmp)
        work = root / "workspace"
        work.mkdir()
        (work / "sample.txt").write_text(PROBE + "\n")
        config = root / "client.toml"
        template = (ROOT / "examples" / (client + ".toml")).read_text()
        assert template.count(origin) == 1 and template.count("[[api]]") == 1
        config.write_text(template.replace(origin, f"http://127.0.0.1:{server.server_port}"))
        server.calls = []
        server.requested_read = server.saw_read = False
        result = subprocess.run(
            [
                box,
                "run",
                "--workspace",
                work,
                "-c",
                config,
                *tools,
                "--timeout",
                "22",
                "--",
                *args,
            ],
            env={"HOME": tmp, "PATH": "/bin:/usr/bin", key: DUMMY},
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=35,
            cwd=tmp,
        )
        print(
            client,
            "exit",
            result.returncode,
            "workspace read",
            server.saw_read,
            "paths and host authentication",
            server.calls,
            flush=True,
        )
        if (
            result.returncode
            or TEXT not in result.stdout
            or not server.calls
            or not server.requested_read
            or not server.saw_read
            or not all(x[1] for x in server.calls)
            or DUMMY in result.stdout + result.stderr
        ):
            print((result.stderr + result.stdout)[-1250:], flush=True)
            return False
        return True


if __name__ == "__main__":
    with ThreadingHTTPServer(("127.0.0.1", 0), Endpoint) as httpd:
        thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        thread.start()
        try:
            passed = [
                run(Path(sys.argv[1]).resolve(), client, httpd)
                for client in sys.argv[2:] or CLIENTS
            ]
        finally:
            httpd.shutdown()
            thread.join(timeout=5)
        sys.exit(0 if all(passed) else 1)
