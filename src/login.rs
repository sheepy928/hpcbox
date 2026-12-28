//! Resolve a native, file-backed subscription without loading any CLI configuration.
//! Only the official client refreshes tokens. Never put these paths in a saved View.
use crate::{
    agent::Client,
    config::{disjoint, Mount, Policy},
    cswap,
    state::{self, uid},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const LIMIT: u64 = 1024 * 1024;
// Keep the parent of Claude's storage writable in refresh mode. Claude
// versions can lock both this directory's child and a sibling, claude.lock.
pub const CLAUDE_STORAGE: &str = "/login/claude";

fn secure_read(path: &Path) -> Result<Value> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("cannot open the selected login file")?;
    let m = file.metadata()?;
    ensure!(
        m.is_file()
            && m.uid() == uid()
            && m.nlink() == 1
            && m.mode() & 0o077 == 0
            && m.len() <= LIMIT,
        "expected a private, owned, single-link regular login file"
    );
    let mut raw = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut raw)?;
    ensure!(raw.len() as u64 <= LIMIT, "oversized login");
    serde_json::from_slice(&raw).map_err(|_| anyhow::anyhow!("invalid login JSON"))
}

fn required(v: &Value) -> Result<&str> {
    v.as_str()
        .filter(|s| !s.trim().is_empty())
        .context("incomplete subscription login")
}

// Only these fields can enter the client or be updated by it. In particular,
// Claude may also keep tokens for unrelated MCP servers in the same file.
fn fields(data: &Value, names: &[&str]) -> Value {
    Value::Object(
        names
            .iter()
            .filter_map(|name| data.get(name).map(|v| (name.to_string(), v.clone())))
            .collect(),
    )
}

fn subscription(client: Client, src: &Value, refresh: bool) -> Result<Value> {
    match client {
        Client::Codex => {
            ensure!(
                src["auth_mode"] == "chatgpt"
                    && [
                        "OPENAI_API_KEY",
                        "personal_access_token",
                        "bedrock_api_key",
                        "bedrock_access_keys"
                    ]
                    .iter()
                    .all(|k| src[*k].is_null()),
                "expected a ChatGPT login without API keys"
            );
            let t = &src["tokens"];
            required(&t["access_token"])?;
            required(&t["id_token"])?;
            for value in [&t["account_id"], &src["last_refresh"]] {
                if !value.is_null() {
                    required(value)?;
                }
            }
            if refresh {
                required(&t["refresh_token"])?;
                required(&t["account_id"])?;
            }
            let mut auth = fields(src, &["auth_mode", "last_refresh"]);
            auth["OPENAI_API_KEY"] = Value::Null;
            auth["tokens"] = fields(
                t,
                &["access_token", "refresh_token", "id_token", "account_id"],
            );
            // A read-only mount alone cannot prevent a server-side token
            // rotation. Do not give the client a usable refresh grant unless
            // it has an exclusive, writable session. Codex expects a string.
            if !refresh {
                auth["tokens"]["refresh_token"] = json!("");
            }
            Ok(auth)
        }
        Client::Claude => {
            let t = &src["claudeAiOauth"];
            required(&t["accessToken"])?;
            required(&t["subscriptionType"]).context("expected a Claude subscription")?;
            for key in ["accountUuid", "organizationUuid", "rateLimitTier"] {
                if !t[key].is_null() {
                    required(&t[key])?;
                }
            }
            ensure!(
                t["scopes"].is_null()
                    || t["scopes"]
                        .as_array()
                        .is_some_and(|v| v.iter().all(Value::is_string)),
                "invalid Claude OAuth scopes"
            );
            let expiry = t["expiresAt"]
                .as_u64()
                .context("expected a Claude OAuth expiry")?;
            if refresh {
                required(&t["refreshToken"])?;
                if !t["refreshTokenExpiresAt"].is_null() {
                    let end = t["refreshTokenExpiresAt"]
                        .as_u64()
                        .context("invalid login lifetime")?;
                    ensure!(
                        u128::from(end) > SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
                        "Claude sign-in expired, renew the login with Claude Code"
                    );
                }
            } else {
                ensure!(
                    u128::from(expiry)
                        > SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() + 300_000,
                    "Claude login expired or near expiry, renew it or use --refresh"
                );
            }
            let mut oauth = fields(
                t,
                &[
                    "accessToken",
                    "refreshToken",
                    "expiresAt",
                    "refreshTokenExpiresAt",
                    "accountUuid",
                    "organizationUuid",
                    "scopes",
                    "subscriptionType",
                    "rateLimitTier",
                ],
            );
            if !refresh {
                oauth["refreshToken"] = Value::Null;
            }
            Ok(json!({"claudeAiOauth":oauth}))
        }
    }
}

fn configured(key: &str, fallback: PathBuf) -> PathBuf {
    env::var_os(key)
        .filter(|s| !s.is_empty())
        .map_or(fallback, PathBuf::from)
}

pub struct Source {
    client: Client,
    path: PathBuf,
    home: PathBuf,
    selection: Option<(u32, cswap::Selection)>,
    refresh: bool,
}

impl Source {
    pub fn resolve(
        client: Client,
        slot: Option<u32>,
        refresh: bool,
        policy: &Policy,
    ) -> Result<Self> {
        let home = PathBuf::from(env::var_os("HOME").context("HOME required")?).canonicalize()?;
        let selection = slot
            .map(|n| Ok::<_, anyhow::Error>((n, cswap::resolve(n, &home)?)))
            .transpose()?;
        let codex = configured("CODEX_HOME", home.join(".codex"));
        let claude = configured("CLAUDE_CONFIG_DIR", home.join(".claude"));
        let secure = if env::var_os("CLAUDE_SECURESTORAGE_CONFIG_DIR").is_some() {
            configured("CLAUDE_SECURESTORAGE_CONFIG_DIR", home.join(".claude"))
        } else {
            claude.clone()
        };
        let dir = match (&selection, client) {
            (Some((_, s)), Client::Claude) => s.file.parent().unwrap(),
            (None, Client::Claude) => &secure,
            (None, Client::Codex) => &codex,
            _ => bail!("--cswap requires claude"),
        };
        ensure!(
            dir.is_absolute() && !dir.is_symlink(),
            "expected an absolute login directory without a final symlink"
        );
        let dir = dir
            .canonicalize()
            .context("missing selected CLI login directory")?;
        let meta = dir.metadata()?;
        ensure!(
            meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o022 == 0,
            "login directory must be owned and protected against shared writes"
        );
        // Check the actual workspace policy, including worker and agent-only mounts.
        // Never let a broad data mount reintroduce either CLI's host profile.
        let mut protected = vec![
            dir.clone(),
            home.join(".codex"),
            home.join(".claude"),
            home.join(".claude.json"),
            home.join(".local/share/claude-swap"),
            codex,
            claude,
            secure,
        ];
        if let Some((_, s)) = &selection {
            protected.push(s.root.clone())
        }
        if let Some(base) = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            protected.push(base.join("claude-swap"));
        }
        for root in protected {
            if let Ok(path) = root.canonicalize() {
                ensure!(
                    policy.view.all().all(|m| disjoint(&path, &m.source))
                        && policy.state.as_ref().is_none_or(|p| disjoint(&path, p)),
                    "keep personal profiles and login stores outside workspace mounts and state"
                );
            }
        }
        let path = dir.join(match client {
            Client::Codex => "auth.json",
            Client::Claude => ".credentials.json",
        });
        if refresh {
            ensure!(
                path.symlink_metadata()?.mode() & 0o200 != 0,
                "refresh requires a writable login"
            );
        }
        let source = Self {
            client,
            path,
            home,
            selection,
            refresh,
        };
        source.project(&secure_read(&source.path)?)?;
        Ok(source)
    }

    fn project(&self, raw: &Value) -> Result<Value> {
        let auth = subscription(self.client, raw, self.refresh)?;
        if let Some((_, slot)) = &self.selection {
            let oauth = &auth["claudeAiOauth"];
            // Older Claude logins have no embedded identifiers. For these,
            // cswap's verified profile identity is the available binding.
            for (field, expected) in [
                ("accountUuid", &slot.account),
                ("organizationUuid", &slot.organization),
            ] {
                ensure!(
                    oauth[field].is_null() || oauth[field].as_str() == Some(expected.as_str()),
                    "stored login identity does not match cswap slot"
                );
            }
        }
        Ok(auth)
    }

    fn check_slot(&self) -> Result<()> {
        if let Some((slot, expected)) = &self.selection {
            ensure!(
                cswap::resolve(*slot, &self.home)? == *expected,
                "cswap selection changed during run"
            );
        }
        Ok(())
    }

    pub fn stage(self, controller_home: &Path) -> Result<Login> {
        let dir = self.path.parent().unwrap();
        // A directory lock stays valid across file replacement. It is independent
        // of native commit locks, which must not be held across a network request.
        let lock = File::open(dir)?;
        lock_file(&lock, self.refresh).context("login in use by another hpcbox controller")?;
        self.check_slot()?;
        let staged = self.project(&secure_read(&self.path)?)?;
        let private = state::temporary()?;
        let mut dir = private.path().to_owned();
        if self.client == Client::Claude {
            dir.push(Path::new(CLAUDE_STORAGE).strip_prefix("/login")?);
            state::private_dir(&dir)?;
        }
        let path = dir.join(self.path.file_name().unwrap());
        save(&path, &staged)?;
        Ok(Login {
            source: self,
            controller_home: controller_home.to_owned(),
            staged_path: path,
            _lock: lock,
            private,
            baseline: staged.clone(),
            staged,
            last: Instant::now(),
            pending: None,
        })
    }
}

fn lock_file(file: &File, exclusive: bool) -> Result<()> {
    let kind = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    // SAFETY: a valid fd remains owned for the lifetime of this lock.
    if unsafe { libc::flock(file.as_raw_fd(), kind | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn save(path: &Path, value: &Value) -> Result<()> {
    let parent = path.parent().unwrap();
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut tmp, value)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

// Honor the clients' own short-lived commit locks as well as our run lock.
// Never remove a lock that we did not acquire or break a "stale" lock.
#[derive(Default)]
struct Commit {
    files: Vec<File>,
    dirs: Vec<PathBuf>,
}
impl Drop for Commit {
    fn drop(&mut self) {
        for p in self.dirs.iter().rev() {
            let _ = fs::remove_dir(p);
        }
    }
}
impl Commit {
    fn file(&mut self, path: PathBuf) -> Result<()> {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let m = f.metadata()?;
        ensure!(
            m.is_file() && m.uid() == uid() && m.nlink() == 1,
            "invalid login lock"
        );
        lock_file(&f, true)?;
        self.files.push(f);
        Ok(())
    }
    fn acquire(source: &Source) -> Result<Self> {
        let mut guard = Self::default();
        let dir = source.path.parent().unwrap();
        if let Some((num, slot)) = &source.selection {
            guard.file(slot.root.join(format!("credentials/.consume-{num}.lock")))?;
            guard.file(slot.root.join(".lock"))?;
        }
        match source.client {
            Client::Codex => guard.file(dir.join("auth.json.lock"))?,
            Client::Claude => {
                let mut legacy = dir.as_os_str().to_owned();
                legacy.push(".lock");
                for p in [dir.join(".oauth_refresh.lock"), PathBuf::from(legacy)] {
                    fs::create_dir(&p)?;
                    guard.dirs.push(p);
                }
            }
        }
        Ok(guard)
    }
}

pub struct Login {
    source: Source,
    controller_home: PathBuf,
    staged_path: PathBuf,
    _lock: File,
    private: tempfile::TempDir,
    baseline: Value,
    staged: Value,
    last: Instant,
    pending: Option<Instant>,
}

impl Login {
    pub fn mount(&self) -> Mount {
        Mount {
            source: self.private.path().to_owned(),
            target: "/login".into(),
            writable: self.source.refresh,
            agent_only: true,
        }
    }

    pub fn sync(&mut self, final_check: bool) -> Result<()> {
        if !self.source.refresh || (!final_check && self.last.elapsed() < Duration::from_secs(1)) {
            return Ok(());
        }
        self.last = Instant::now();
        loop {
            match self.commit() {
                Ok(()) => {
                    self.pending = None;
                    return Ok(());
                }
                Err(e) => {
                    // A short in-place write or a busy native lock can be transient.
                    if self.pending.get_or_insert_with(Instant::now).elapsed()
                        >= Duration::from_secs(5)
                    {
                        return Err(e.context("cannot safely persist refreshed login, check the original CLI login before retrying"));
                    }
                    if !final_check {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
        }
    }

    fn commit(&mut self) -> Result<()> {
        let src = &self.source;
        let mut path = self.staged_path.clone();
        if src.client == Client::Codex {
            // Some clients replace the path itself on an atomic save, while
            // others resolve the symlink before renaming. Watch both cases.
            let link = self.controller_home.join(".codex/auth.json");
            if link.symlink_metadata()?.is_symlink() {
                ensure!(
                    fs::read_link(link)? == Path::new("/login/auth.json"),
                    "unexpected login link"
                );
            } else {
                path = link;
            }
        }
        let parent = path.parent().unwrap();
        ensure!(
            parent.canonicalize()? == parent,
            "unexpected login directory"
        );
        // The CLI may save other data (e.g. Codex agent_identity) in its
        // private file. Only the subscription projection can leave this run.
        let next = src.project(&secure_read(&path)?)?;
        if next == self.staged {
            return Ok(());
        }
        let (parent, keys): (&str, &[&str]) = match src.client {
            Client::Codex => {
                ensure!(
                    next["tokens"]["account_id"] == self.staged["tokens"]["account_id"],
                    "Codex account changed"
                );
                ("tokens", &["access_token", "refresh_token", "id_token"])
            }
            Client::Claude => {
                let key = "claudeAiOauth";
                for field in ["accountUuid", "organizationUuid"] {
                    ensure!(
                        next[key][field].is_null()
                            || self.baseline[key][field].is_null()
                            || next[key][field] == self.baseline[key][field],
                        "Claude login identity changed"
                    );
                }
                (
                    key,
                    &[
                        "accessToken",
                        "refreshToken",
                        "expiresAt",
                        "refreshTokenExpiresAt",
                        "scopes",
                        "subscriptionType",
                        "rateLimitTier",
                    ],
                )
            }
        };
        if keys[..2]
            .iter()
            .all(|k| next[parent][*k] == self.baseline[parent][*k])
        {
            self.staged = next;
            return Ok(());
        }
        let _guard = Commit::acquire(src).context("login commit lock unavailable")?;
        src.check_slot()?;
        let mut updated = secure_read(&src.path)?;
        ensure!(
            src.project(&updated)? == self.baseline,
            "host login changed, refusing to overwrite"
        );
        if src.client == Client::Codex {
            required(&next["last_refresh"])?;
            updated["last_refresh"] = next["last_refresh"].clone();
        } else {
            let expiry = next[parent]["expiresAt"]
                .as_u64()
                .context("invalid expiry")?;
            ensure!(
                Some(expiry) >= self.baseline[parent]["expiresAt"].as_u64()
                    && u128::from(expiry)
                        > SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
                "Claude returned a stale token"
            );
        }
        for &k in keys {
            if let Some(value) = next[parent].get(k) {
                updated[parent][k] = value.clone();
            }
        }
        let baseline = src.project(&updated)?;
        save(&src.path, &updated)?;
        self.baseline = baseline;
        self.staged = next;
        eprintln!("hpcbox: saved native login refresh");
        Ok(())
    }
}
