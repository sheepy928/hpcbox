//! The signed-in client and the project run in separate sibling sandboxes.
//! The only bridge is a stdio MCP stream, never a host-side command interpreter.
use crate::{
    config::{Mount, Network, Options, Policy, View},
    login::{Source, CLAUDE_STORAGE},
    sandbox::{Running, Sandbox, Sockets, BIN},
    state, Session,
};
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::{
    collections::BTreeMap,
    env, fs, io,
    net::Shutdown,
    os::{
        fd::OwnedFd,
        unix::{
            fs::{symlink, MetadataExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::Command,
    thread,
};

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Client {
    Codex,
    Claude,
}

impl Client {
    fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
        }
    }
}

#[derive(clap::Args)]
#[command(
    after_help = "Only the native CLI gets host networking by default. Workspace options apply to a separate tool sandbox. The CLI starts with a fresh profile. Provide a prompt after -- or on stdin."
)]
pub struct Args {
    /// Official standalone client to start in non-interactive mode.
    client: Client,
    /// Select an existing Claude Code cswap session without switching accounts.
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    cswap: Option<u32>,
    /// Let the CLI rotate OAuth credentials and save the refresh to this login.
    #[arg(long)]
    refresh: bool,
    /// Validate the selected login and policy without launching or writing state.
    #[arg(long,conflicts_with_all=["check","prompt"])]
    plan: bool,
    /// Verify sign-in with the native CLI offline. No prompt, model or Slurm call.
    #[arg(long, conflicts_with = "prompt")]
    check: bool,
    /// Trusted standalone client binary (defaults to lookup on the host PATH).
    #[arg(long)]
    client_bin: Option<PathBuf>,
    /// Model name to pass to the client.
    #[arg(long)]
    model: Option<String>,
    /// Stream the client's own JSON events.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    options: Options,
    /// One prompt. Omit to read the prompt from stdin.
    #[arg(last = true)]
    prompt: Option<String>,
}

fn client_mounts(client: Client, bin: Option<PathBuf>, policy: &Policy) -> Result<Vec<Mount>> {
    let name = client.name();
    let path = bin
        .or_else(|| {
            env::split_paths(&env::var_os("PATH")?)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(name))
                .find(|p| p.is_file())
        })
        .context("standalone client not found, set --client-bin")?
        .canonicalize()?;
    let mut files = vec![(path.clone(), name)];
    if client == Client::Codex {
        let dir = path.parent().context("invalid client executable")?;
        for (relative, target) in [
            ("codex-code-mode-host", "codex-code-mode-host"),
            ("codex-exec-server", "codex-exec-server"),
            ("../codex-resources/bwrap", "bwrap"),
        ] {
            let helper = dir.join(relative);
            if helper.is_file() {
                files.push((helper.canonicalize()?, target));
            }
        }
    }
    files
        .into_iter()
        .map(|(source, target)| {
            let m = source.metadata()?;
            ensure!(
                m.is_file()
                    && m.mode() & 0o111 != 0
                    && m.mode() & 0o022 == 0
                    && (m.uid() == state::uid() || m.uid() == 0),
                "expected trusted, executable client files without shared write access"
            );
            ensure!(
                policy.view.all().all(|m| !source.starts_with(&m.source))
                    && policy.state.as_ref().is_none_or(|p| !source.starts_with(p)),
                "keep the signed-in client and helpers outside workspace mounts and state"
            );
            Ok(Mount {
                source,
                target: Path::new("/tools").join(target),
                writable: false,
                agent_only: true,
            })
        })
        .collect()
}

const GUIDE: &str = concat!(
    "The project is in a separate hpcbox sandbox. Use the hpcbox MCP shell tool for ALL ",
    "project file access, edits, commands and verification. It starts in the project root ",
    "each time. This client's own directory is empty. When available, use the hpcbox MCP ",
    "scheduler tool for Slurm. Check jobs before retrying submissions."
);

fn setup(client: Client, home: &Path) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    match client {
        Client::Codex => {
            let dir = home.join(".codex");
            state::private_dir(&dir)?;
            symlink("/login/auth.json", dir.join("auth.json"))?;
            fs::write(
                dir.join("config.toml"),
                format!(
                    r#"
cli_auth_credentials_store = "file"
forced_login_method = "chatgpt"
default_permissions = "controller"
approval_policy = "never"
web_search = "disabled"
check_for_update_on_startup = false
developer_instructions = "{GUIDE}"
[features]
hooks = false
plugins = false
apps = false
memories = false
skip_host_skill_discovery = true
shell_tool = false
[permissions.controller.filesystem]
":root" = "read"
"/login" = "deny"
"/home/box/.codex" = "deny"
[permissions.controller.network]
enabled = false
[mcp_servers.hpcbox]
command = "{BIN}"
args = ["__connect"]
required = true
tool_timeout_sec = 420
enabled_tools = ["shell", "hpcbox"]
[mcp_servers.hpcbox.tools.shell]
approval_mode = "approve"
[mcp_servers.hpcbox.tools.hpcbox]
approval_mode = "approve"
[projects."/controller"]
trust_level = "trusted"
"#
                ),
            )?;
        }
        Client::Claude => {
            for (k, v) in [
                ("CLAUDE_SECURESTORAGE_CONFIG_DIR", CLAUDE_STORAGE),
                ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
                ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
                ("DISABLE_AUTOUPDATER", "1"),
                ("ENABLE_CLAUDEAI_MCP_SERVERS", "false"),
                ("ENABLE_TOOL_SEARCH", "false"),
                ("MCP_TOOL_TIMEOUT", "420000"),
            ] {
                env.insert(k.into(), v.into());
            }
        }
    }
    Ok(env)
}

fn command(args: &Args) -> Vec<String> {
    let client = args.client;
    if args.check {
        return vec![BIN.into(), "__login_status".into(), client.name().into()];
    }
    let mut cmd = vec![format!("/tools/{}", client.name())];
    let mcp = json!({"mcpServers":{"hpcbox":{"type":"stdio","command":BIN,"args":["__connect"]}}})
        .to_string();
    let flags: &[&str] = match client {
        Client::Codex => &[
            "exec",
            "--ephemeral",
            "--ignore-rules",
            "--skip-git-repo-check",
        ],
        Client::Claude => &[
            "-p",
            "--restricted",
            "--disable-slash-commands",
            "--strict-mcp-config",
            "--mcp-config",
            &mcp,
            "--tools",
            "",
            "--allowedTools",
            "mcp__hpcbox__shell",
            "mcp__hpcbox__hpcbox",
            "--permission-mode",
            "dontAsk",
            "--permission-prompts",
            "none",
            "--no-session-persistence",
            "--append-system-prompt",
            GUIDE,
        ],
    };
    cmd.extend(flags.iter().map(|f| f.to_string()));
    if let Some(model) = &args.model {
        cmd.push(format!("--model={model}"));
    }
    if args.json {
        match client {
            Client::Codex => cmd.push("--json".into()),
            Client::Claude => cmd.extend([
                "--output-format".into(),
                "stream-json".into(),
                "--verbose".into(),
            ]),
        }
    }
    if let Some(prompt) = &args.prompt {
        cmd.extend(["--".into(), prompt.clone()]);
    } else if client == Client::Codex {
        cmd.push("-".into());
    }
    cmd
}

pub fn check(client: Client) -> Result<()> {
    ensure!(
        Path::new("/box/init.json").is_file(),
        "requires the hpcbox controller"
    );
    let mut cmd = Command::new(format!("/tools/{}", client.name()));
    let flags: &[&str] = match client {
        Client::Codex => &["login", "status"],
        Client::Claude => &["auth", "status", "--json"],
    };
    let out = cmd.args(flags).output()?;
    let ok = out.status.success()
        && match client {
            Client::Codex => [&out.stderr, &out.stdout]
                .iter()
                .any(|s| String::from_utf8_lossy(s).contains("Logged in using ChatGPT")),
            Client::Claude => {
                let data =
                    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap_or_default();
                data["loggedIn"] == true && data["authMethod"] == "claude.ai"
            }
        };
    ensure!(ok, "client did not confirm subscription sign-in");
    println!(
        "{}",
        json!({"client":client.name(),"login":if client==Client::Claude{"claude.ai"}else{"ChatGPT"},"offline":true})
    );
    Ok(())
}

pub fn run(mut args: Args, state: Option<PathBuf>) -> Result<i32> {
    ensure!(
        args.cswap.is_none() || args.client == Client::Claude,
        "--cswap requires claude"
    );
    let p = Policy::load(std::mem::take(&mut args.options), state)?;
    ensure!(
        p.entrypoint.is_empty() && p.api.is_empty(),
        "agent supplies its own entrypoint and cannot use an API proxy"
    );
    ensure!(
        p.env
            .keys()
            .all(|k| !["CODEX_", "CLAUDE_", "ANTHROPIC_", "OPENAI_"]
                .iter()
                .any(|x| k.starts_with(x))),
        "do not forward client variables to workspace tools"
    );
    ensure!(
        p.view.all().all(|m| !m.target.starts_with("/login")),
        "reserve /login for subscription mode"
    );
    let mut mounts = client_mounts(args.client, args.client_bin.take(), &p)?;
    let source = Source::resolve(args.client, args.cswap, args.refresh, &p)?;
    if args.plan {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"client":args.client.name(),"cswap":args.cswap,
            "refresh":args.refresh,"controller_network":"host","workspace_policy":p.plan()}))?
        );
        return Ok(0);
    }

    let home = state::temporary()?;
    let mut login = source.stage(home.path())?;
    mounts.push(login.mount());
    let cwd = state::temporary()?;
    let view = View {
        workspace: Mount {
            source: cwd.path().into(),
            target: "/controller".into(),
            writable: false,
            agent_only: true,
        },
        mounts,
        path_prepend: vec![],
    };
    view.validate(None)?;
    let env = setup(args.client, home.path())?;
    let sockets = Sockets {
        dir: state::temporary()?,
        ports: vec![],
        slurm: false,
        mcp: !args.check,
    };
    let controller = Sandbox {
        view: &view,
        home: home.path(),
        env: &env,
        network: if args.check {
            Network::None
        } else {
            Network::Host
        },
        gpus: None,
        limits: &p.limits,
        sockets: Some(&sockets),
        script: None,
    };
    let cmd = command(&args);
    if args.check {
        return controller.execute(&cmd);
    }
    eprintln!(
        "hpcbox: signed-in client uses host networking. Workspace network: {:?}. Login refresh: {}.",
        p.network, args.refresh
    );
    let session = Session::start(&p)?;
    let tool_home = state::temporary()?;
    let tools = Sandbox {
        view: &p.view,
        home: tool_home.path(),
        env: &p.env,
        network: p.network,
        gpus: p.gpu.then_some(0),
        limits: &p.limits,
        sockets: Some(&session.sockets),
        script: None,
    };
    let listener = UnixListener::bind(sockets.dir.path().join("mcp.sock"))?;
    listener.set_nonblocking(true)?;
    let mut worker: Option<Running> = None;
    let mut cleanups = vec![];
    let result = controller.execute_with(&cmd, || {
        login.sync(false)?;
        if let Some(child) = worker.as_mut() {
            if child.child.try_wait()?.is_some() {
                // Its files can take a while. Keep watching the login and signals.
                let ended = worker.take();
                cleanups.push(thread::spawn(|| drop(ended)));
            }
        }
        match listener.accept() {
            Ok((stream, _)) => {
                // One connection at a time. Reconnects start a clean process with the
                // same scoped ledger. The parent relays no user-supplied file names.
                if worker.is_none() {
                    stream.set_nonblocking(false)?;
                    let input = OwnedFd::from(stream.try_clone()?);
                    let output = OwnedFd::from(stream);
                    worker = Some(tools.spawn(
                        &[BIN.into(), "__mcp".into()],
                        Some((input.into(), output.into())),
                    )?);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    });
    // Save the login first here as well.
    let saved = login.sync(true);
    drop(worker);
    for cleanup in cleanups {
        let _ = cleanup.join();
    }
    saved?;
    result
}

pub fn connect() -> Result<()> {
    let mut socket = UnixStream::connect("/run/hpcbox/mcp.sock")?;
    let mut send = socket.try_clone()?;
    thread::spawn(move || {
        let _ = relay(&mut io::stdin().lock(), &mut send);
        let _ = send.shutdown(Shutdown::Write);
    });
    relay(&mut socket, &mut io::stdout().lock())?;
    Ok(())
}

// Flush short JSON-RPC frames immediately even when the other end of the
// pipe is waiting for a response before writing its next request.
fn relay(input: &mut impl io::Read, output: &mut impl io::Write) -> io::Result<()> {
    let mut buf = [0; 8192];
    loop {
        match input.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                output.write_all(&buf[..n])?;
                output.flush()?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}
