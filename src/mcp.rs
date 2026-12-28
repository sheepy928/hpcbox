//! Stdio MCP endpoint inside the credential-free workspace sandbox.
//! Shell commands stay here. Slurm operations use the scoped broker only.
use crate::slurm::{self, Payload, Request, Sizes};
use anyhow::{bail, ensure, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Read, Write},
    num::NonZeroU32,
    os::{
        fd::OwnedFd,
        unix::{
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const MAX_LINE: usize = 256 * 1024;
const MAX_OUTPUT: usize = 64 * 1024;

fn shell_tool() -> Value {
    json!({
        "name": "shell",
        "description": concat!(
            "Run a Bash command in the workspace sandbox. Each call starts in the workspace ",
            "with stdin closed. Returns exit_code, signal, timed_out, truncated and output ",
            "(first 64 KiB of combined stdout and stderr). Use for editing and verification."
        ),
        "inputSchema":{
            "type":"object", "additionalProperties":false, "required":["command"],
            "properties":{
                "command":{"type":"string","minLength":1,"maxLength":131071},
                "timeout":{"type":"integer","minimum":1,"maximum":300,"default":60,
                           "description":"Maximum run time in seconds."}
            }
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shell {
    command: String,
    timeout: Option<u32>,
}

fn shell(args: Shell) -> Result<Value> {
    let timeout = args.timeout.unwrap_or(60);
    ensure!(
        (1..=300).contains(&timeout),
        "timeout must be 1..300 seconds"
    );
    ensure!(
        !args.command.trim().is_empty()
            && args.command.len() < 128 * 1024
            && !args.command.contains('\0'),
        "command must be nonempty, below 128 KiB and free of NUL"
    );
    // Drain even after the cap, so a noisy job cannot block on a full pipe.
    // No background process holding stdout open can delay a response after exit.
    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    let output = OwnedFd::from(writer);
    let mut child = Command::new("/bin/bash")
        .args(["--noprofile", "--norc", "-c", &args.command])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output)
        .spawn()?;
    let start = Instant::now();
    let budget = Duration::from_secs(timeout.into());
    let mut text = Vec::new();
    let mut buf = [0u8; 8192];
    let mut timed_out = false;
    let mut truncated = false;
    let mut status = None;
    let status = loop {
        if status.is_none() {
            status = child.try_wait()?;
            if status.is_none() && start.elapsed() >= budget {
                timed_out = true;
                // SAFETY: process_group(0) created this child's own group. Its leader is
                // still unreaped, so its pid cannot have been recycled.
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                status = Some(child.wait()?);
            }
        }
        let count = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                // SAFETY: only signal the process group while we still own its leader.
                if status.is_none() {
                    unsafe {
                        libc::kill(-(child.id() as i32), libc::SIGKILL);
                    }
                    let _ = child.wait();
                }
                return Err(e.into());
            }
        };
        let keep = count.min(MAX_OUTPUT - text.len());
        text.extend_from_slice(&buf[..keep]);
        truncated |= count > keep;
        if let Some(exit) = status {
            if count == 0 || truncated {
                break exit;
            }
        } else if count == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    Ok(json!({
        "exit_code":status.code(), "signal":status.signal(), "timed_out":timed_out,
        "truncated":truncated, "output":String::from_utf8_lossy(&text)
    }))
}

fn slurm_tool() -> Value {
    json!({
        "name": "hpcbox",
        "description": concat!(
            "Manage this sandbox's Slurm jobs. jobs lists tickets. submit takes exactly one ",
            "of argv or script and optional job totals (nodes, cpus, mem_mb, minutes, gpus). ",
            "Sizes in a script's #SBATCH lines apply unless given here. Its other #SBATCH ",
            "lines have no effect and are listed in the reply. Read job output with logs. ",
            "Check jobs before retrying a submission, unless Slurm refused it. ",
            "status, wait, logs and cancel require ",
            "the returned local ticket, not the Slurm ID. wait polls until accounting confirms ",
            "completion or timed_out is true. On timeout keep monitoring the same ticket. ",
            "Check job.state and job.exit_code. logs returns a bounded tail of stdout or stderr."
        ),
        "inputSchema": {
            "type":"object", "additionalProperties":false, "required":["action"],
            "properties":{
                "action":{"type":"string","enum":["jobs","submit","status","wait","logs","cancel"]},
                "ticket":{"type":"integer","minimum":1},
                "argv":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":1024,
                        "description":"Exact guest executable and arguments for the worker."},
                "script":{"type":"string","minLength":1,
                          "description":"Inline Bash source for the worker, up to 128 KiB."},
                "nodes":{"type":"integer","minimum":1,"maximum":1024,"default":1},
                "cpus":{"type":"integer","minimum":1,
                        "description":"Unset: from the script's #SBATCH lines, else 1."},
                "mem_mb":{"type":"integer","minimum":1,
                          "description":"MiB for the whole job. Unset: from the script, else a share per CPU."},
                "minutes":{"type":"integer","minimum":1,
                           "description":"Unset: from the script, else 10."},
                "gpus":{"type":"integer","minimum":0,
                        "description":"Unset: from the script, else 0."},
                "timeout":{"type":"integer","minimum":0,"maximum":300,"default":120,
                           "description":"wait only, seconds before returning the latest status."},
                "interval":{"type":"integer","minimum":3,"maximum":60,"default":8,
                            "description":"wait only, seconds between polls."},
                "stderr":{"type":"boolean","default":false,"description":"logs only."},
                "bytes":{"type":"integer","minimum":1,"maximum":65536,"default":16384,
                         "description":"logs only."}
            }
        }
    })
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Jobs {},
    Submit {
        argv: Option<Vec<String>>,
        script: Option<String>,
        nodes: Option<u32>,
        cpus: Option<u32>,
        mem_mb: Option<u32>,
        minutes: Option<u32>,
        gpus: Option<u32>,
    },
    Status {
        ticket: NonZeroU32,
    },
    Wait {
        ticket: NonZeroU32,
        timeout: Option<u32>,
        interval: Option<u32>,
    },
    Logs {
        ticket: NonZeroU32,
        stderr: Option<bool>,
        bytes: Option<u32>,
    },
    Cancel {
        ticket: NonZeroU32,
    },
}

fn execute(action: Action, mut broker: impl FnMut(Request) -> Result<Value>) -> Result<Value> {
    let request = match action {
        Action::Jobs {} => Request::Jobs,
        Action::Status { ticket } => Request::Status {
            ticket: ticket.get(),
        },
        Action::Cancel { ticket } => Request::Cancel {
            ticket: ticket.get(),
        },
        Action::Logs {
            ticket,
            stderr,
            bytes,
        } => Request::Logs {
            ticket: ticket.get(),
            stderr: stderr.unwrap_or(false),
            bytes: bytes.unwrap_or(16384),
        },
        Action::Submit {
            argv,
            script,
            nodes,
            cpus,
            mem_mb,
            minutes,
            gpus,
        } => {
            let payload = match (argv, script) {
                (Some(args), None) => Payload::Argv(args),
                (None, Some(text)) => Payload::Script(text),
                _ => bail!("submit requires exactly one of argv or inline script"),
            };
            // The broker performs the same admission and payload checks as for CLI requests.
            let sizes = Sizes {
                nodes,
                cpus,
                mem_mb,
                minutes,
                gpus,
            };
            return slurm::submit(&sizes, payload, broker);
        }
        Action::Wait {
            ticket,
            timeout,
            interval,
        } => {
            let timeout = timeout.unwrap_or(120);
            let interval = interval.unwrap_or(8);
            ensure!(timeout <= 300, "timeout must be 0..300 seconds");
            ensure!(
                (3..=60).contains(&interval),
                "interval must be 3..60 seconds"
            );
            let start = Instant::now();
            let budget = Duration::from_secs(timeout.into());
            loop {
                let mut result = broker(Request::Status {
                    ticket: ticket.get(),
                })?;
                let done = result["job"]["elapsed_secs"].is_number();
                let remaining = budget.saturating_sub(start.elapsed());
                if done || remaining.is_zero() {
                    result["timed_out"] = json!(!done);
                    return Ok(result);
                }
                std::thread::sleep(Duration::from_secs(interval.into()).min(remaining));
            }
        }
    };
    broker(request)
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}})
}

fn dispatch(mut msg: Value, has_broker: bool) -> Option<Value> {
    if msg["jsonrpc"] != "2.0" || !msg["method"].is_string() {
        return Some(error(Value::Null, -32600, "Invalid request"));
    }
    // Notifications, even ones claiming to call a tool, must never submit a job.
    let id = msg.get("id")?.clone();
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return Some(error(Value::Null, -32600, "Invalid request id"));
    }
    let mut params = msg["params"].take();
    let result = match msg["method"].as_str()? {
        "initialize" => {
            let Some(version) = params["protocolVersion"].as_str() else {
                return Some(error(id, -32602, "Missing protocolVersion"));
            };
            let version = match version {
                "2024-11-05" | "2025-03-26" | "2025-06-18" => version,
                _ => "2025-11-25",
            };
            json!({
                "protocolVersion":version, "capabilities":{"tools":{}},
                "serverInfo":{"name":"hpcbox","version":env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => json!({}),
        "tools/list" => {
            let mut tools = vec![shell_tool()];
            if has_broker {
                tools.push(slurm_tool());
            }
            json!({"tools":tools})
        }
        "tools/call" => {
            let call = match params["name"].as_str() {
                Some("shell") => {
                    let Ok(args) = serde_json::from_value(params["arguments"].take()) else {
                        return Some(error(id, -32602, "Invalid shell arguments"));
                    };
                    shell(args)
                }
                Some("hpcbox") if has_broker => {
                    let Ok(action) = serde_json::from_value(params["arguments"].take()) else {
                        return Some(error(
                            id,
                            -32602,
                            "Invalid hpcbox arguments for this action",
                        ));
                    };
                    execute(action, |request| slurm::client(None, request))
                }
                _ => return Some(error(id, -32602, "Unknown tool")),
            };
            let (failed, text) = match call {
                Ok(value) => (false, value.to_string()),
                Err(e) => (true, e.to_string()),
            };
            json!({"content":[{"type":"text","text":text}], "isError":failed})
        }
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0", "id":id, "result":result}))
}

fn process(mut input: impl BufRead, mut output: impl Write, has_broker: bool) -> Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = input
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if size == 0 {
            return Ok(());
        }
        let reply = if size > MAX_LINE {
            if !line.ends_with(b"\n") {
                input.skip_until(b'\n')?;
            }
            error(Value::Null, -32600, "Request exceeds 256 KiB")
        } else {
            match serde_json::from_slice(&line) {
                Ok(value) => match dispatch(value, has_broker) {
                    Some(result) => result,
                    None => continue,
                },
                Err(_) => error(Value::Null, -32700, "Parse error"),
            }
        };
        serde_json::to_writer(&mut output, &reply)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

pub fn serve() -> Result<()> {
    ensure!(
        Path::new("/box/init.json").is_file()
            && std::env::var_os("HPCBOX_WORKSPACE").is_some()
            && !Path::new("/login").exists(),
        "the MCP server requires an isolated hpcbox workspace without a login mount"
    );
    process(
        io::stdin().lock(),
        io::stdout().lock(),
        Path::new(crate::sandbox::BROKER).exists(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_framing_and_notifications() {
        let mut input = vec![b'x'; MAX_LINE + 20];
        input.extend_from_slice(br#"
not json
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","method":"tools/call","params":{"name":"hpcbox","arguments":{"action":"cancel","ticket":1}}}
{"jsonrpc":"2.0","method":"ping","id":0}
{"jsonrpc":"2.0","method":"tools/list","id":"list"}
"#);
        let mut output = Vec::new();
        process(&input[..], &mut output, true).unwrap();
        let replies: Vec<Value> = serde_json::Deserializer::from_slice(&output)
            .into_iter()
            .collect::<serde_json::Result<_>>()
            .unwrap();
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["error"]["code"], -32600);
        assert_eq!(replies[1]["error"]["code"], -32700);
        assert_eq!(replies[2]["id"], 0);
        assert_eq!(replies[3]["result"]["tools"][0]["name"], "shell");
        assert_eq!(replies[3]["result"]["tools"][1]["name"], "hpcbox");
    }

    #[test]
    fn no_default_that_would_override_a_script() {
        let tool = slurm_tool();
        let sizes = &tool["inputSchema"]["properties"];
        for name in ["cpus", "mem_mb", "minutes", "gpus"] {
            assert!(sizes[name]["default"].is_null(), "{name}");
            assert!(sizes[name]["description"].is_string(), "{name}");
        }
    }

    #[test]
    fn broker_is_optional() {
        let list = json!({"jsonrpc":"2.0","method":"tools/list","id":"list"});
        let reply = dispatch(list, false).unwrap();
        assert_eq!(reply["result"]["tools"], json!([shell_tool()]));
        let call = json!({"jsonrpc":"2.0","method":"tools/call","id":"call",
            "params":{"name":"hpcbox","arguments":{"action":"jobs"}}});
        assert_eq!(dispatch(call, false).unwrap()["error"]["code"], -32602);
    }

    #[test]
    fn shell_merges_and_caps_output() {
        let result = shell(Shell {
            command: "printf one; printf two >&2; printf '%080000d' 1; exit 4".into(),
            timeout: Some(5),
        })
        .unwrap();
        assert_eq!(result["exit_code"], 4);
        assert_eq!(result["truncated"], true);
        let text = result["output"].as_str().unwrap();
        assert!(text.starts_with("onetwo"));
        assert_eq!(text.len(), MAX_OUTPUT);
    }

    #[test]
    fn shell_timeout() {
        let result = shell(Shell {
            command: "sleep 10 & wait".into(),
            timeout: Some(1),
        })
        .unwrap();
        assert_eq!(result["timed_out"], true);
        assert_eq!(result["signal"], libc::SIGKILL);
    }

    #[test]
    fn only_typed_guest_requests() {
        for bad in [
            json!({"action":"jobs","state":"/host"}),
            json!({"action":"status","ticket":0}),
            json!({"action":"submit","path":"/host"}),
            json!({"action":"cancel","slurm_id":1}),
            json!({"action":"confirm_rejection","ticket":1}),
        ] {
            assert!(serde_json::from_value::<Action>(bad).is_err());
        }
        let action = serde_json::from_value(json!({"action":"submit","script":"echo ok"})).unwrap();
        let request = execute(action, |r| Ok(serde_json::to_value(r)?)).unwrap();
        assert_eq!(request["payload"]["script"], "echo ok");
        assert_eq!(request["resources"]["mem_mb"], 0);
        let script = "#SBATCH --mem=2G --partition=other\ntrue";
        let action = json!({"action":"submit","script":script,"cpus":3});
        let reply = execute(serde_json::from_value(action).unwrap(), |r| {
            Ok(serde_json::to_value(r)?)
        })
        .unwrap();
        assert_eq!(reply["resources"]["mem_mb"], 2048);
        assert_eq!(reply["resources"]["cpus"], 3);
        assert_eq!(
            reply["ignored_sbatch_options"],
            json!(["--partition=other"])
        );
        let both = json!({"action":"submit","script":"exit","argv":["true"]});
        assert!(execute(serde_json::from_value(both).unwrap(), |_| unreachable!()).is_err());
    }

    #[test]
    fn wait_uses_accounting_and_never_resubmits() {
        for elapsed in [Value::Null, json!(0)] {
            let args = json!({"action":"wait","ticket":2,"timeout":0});
            let reply = execute(serde_json::from_value(args).unwrap(), |req| {
                assert!(matches!(req, Request::Status { ticket: 2 }));
                Ok(json!({"job":{"elapsed_secs":elapsed}}))
            })
            .unwrap();
            assert_eq!(reply["timed_out"], elapsed.is_null());
        }
    }
}
