//! Linux cswap 1.7 selection. Only consult existing profiles. Running cswap here
//! could rotate a login, switch accounts or link the user's settings into it.
use crate::state::uid;
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const STALE: &str = ".cswap-stale-credentials";
const MAX_METADATA: u64 = 16 * 1024 * 1024;

// The path itself can contain the user's email. Don't derive Debug or serialize.
#[derive(PartialEq, Eq)]
pub struct Selection {
    pub file: PathBuf,
    pub account: String,
    pub organization: String,
    pub root: PathBuf,
}

pub fn resolve(slot: u32, home: &Path) -> Result<Selection> {
    let custom = ["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"]
        .iter()
        .any(|key| env::var_os(key).is_some_and(|v| !v.is_empty()));
    select(slot, home, env::var_os("XDG_DATA_HOME").as_deref(), custom)
}

fn select(slot: u32, home: &Path, xdg: Option<&OsStr>, custom: bool) -> Result<Selection> {
    ensure!(slot > 0, "cswap slots start at 1");
    ensure!(
        home.is_absolute() && !home.is_symlink(),
        "expected an absolute, non-symlink home"
    );
    let base = home.canonicalize().context("cannot resolve home")?;
    // cswap expands ~/ and otherwise ignores relative XDG_DATA_HOME values.
    let data = match xdg.map(Path::new) {
        Some(p) if p.starts_with("~") => base.join(p.strip_prefix("~")?),
        Some(p) if p.is_absolute() => match p.strip_prefix(home) {
            Ok(relative) => base.join(relative),
            Err(_) => p.to_owned(),
        },
        _ => base.join(".local/share"),
    };
    let root = data.join("claude-swap");
    check_dir(&root)?;
    let index = metadata_json(&root.join("sequence.json"))?;
    let row = index["accounts"]
        .get(slot.to_string())
        .context("cswap slot does not exist")?;
    ensure!(
        row.get("kind").is_none_or(|v| v == "oauth"),
        "expected a cswap OAuth account"
    );
    let email = required(&row["email"])?;
    let account = required(&row["uuid"])?;
    let organization = org(row)?;
    let active = match &index["activeAccountNumber"] {
        Value::Null => false,
        Value::String(s) => s.parse::<u32>().ok().context("invalid active slot")? == slot,
        n => n.as_u64().context("invalid active slot")? == u64::from(slot),
    };
    let (profile, identity) = if active {
        ensure!(
            !custom,
            "unset Claude configuration and secure-storage overrides for an active cswap slot"
        );
        let dir = base.join(".claude");
        check_dir(&dir)?;
        (dir, base.join(".claude.json"))
    } else {
        let dir = session(&root.join("sessions"), slot, email)
            .context("selected slot requires an existing, current cswap session")?;
        let identity = dir.join(".claude.json");
        (dir, identity)
    };
    let config = metadata_json(&identity)?;
    let oauth = &config["oauthAccount"];
    ensure!(
        required(&oauth["emailAddress"])? == email
            && required(&oauth["accountUuid"])? == account
            && org(oauth)? == organization,
        "cswap profile identity does not match the selected slot"
    );
    let file = profile.join(".credentials.json");
    // The caller opens and validates the actual login under its refresh lock.
    let meta = file.symlink_metadata().context("missing cswap login")?;
    ensure!(
        meta.is_file() && meta.uid() == uid() && meta.nlink() == 1,
        "invalid cswap login file"
    );
    Ok(Selection {
        file,
        account: account.to_owned(),
        organization: organization.to_owned(),
        root,
    })
}

fn required(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
        .context("missing or invalid cswap identity")
}

fn org(row: &Value) -> Result<&str> {
    match &row["organizationUuid"] {
        Value::Null => Ok(""),
        v => v.as_str().context("invalid cswap organization"),
    }
}

fn check_dir(path: &Path) -> Result<()> {
    let m = path.symlink_metadata().context("missing cswap directory")?;
    ensure!(
        m.is_dir() && m.uid() == uid() && m.mode() & 0o022 == 0 && path.canonicalize()? == path,
        "expected an owned cswap directory without symlinks or shared write access"
    );
    Ok(())
}

fn metadata_json(path: &Path) -> Result<Value> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("cannot open cswap metadata")?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1 && m.uid() == uid() && m.mode() & 0o022 == 0,
        "invalid cswap metadata file"
    );
    ensure!(m.len() <= MAX_METADATA, "oversized cswap metadata");
    let mut data = Vec::new();
    f.take(MAX_METADATA + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_METADATA,
        "oversized cswap metadata"
    );
    serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("malformed cswap metadata"))
}

fn session(sessions: &Path, slot: u32, email: &str) -> Result<PathBuf> {
    check_dir(sessions)?;
    let prefix = format!("{slot}-");
    let name = if email.is_ascii() {
        let slug = email.replace(
            |c: char| !(c.is_ascii_alphanumeric() || "._-".contains(c)),
            "_",
        );
        format!("{prefix}{slug}")
    } else {
        // cswap normalizes Unicode to NFC before creating the ASCII slug.
        // Require a unique candidate and verify its full identity separately.
        let mut found = None;
        for entry in fs::read_dir(sessions)? {
            let name = entry?.file_name();
            if let Some(s) = name.to_str().filter(|s| s.starts_with(&prefix)) {
                ensure!(found.is_none(), "ambiguous cswap session");
                found = Some(s.to_owned());
            }
        }
        found.context("missing cswap session")?
    };
    let dir = sessions.join(&name);
    check_dir(&dir)?;
    // 1.7 marks the profile's sibling. Older releases used the child path.
    for marker in [sessions.join(format!(".{name}{STALE}")), dir.join(STALE)] {
        match marker.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            _ => bail!("stale or unreadable cswap session, renew it in cswap first"),
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{symlink, DirBuilderExt};
    use tempfile::TempDir;

    const NAME: &str = "5-first.last_tag_example.org";
    const EMAIL: &str = "first.last+tag@example.org";

    fn dir(path: &Path) {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .unwrap();
    }

    fn write(path: &Path, value: Value) {
        use std::io::Write;
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        f.write_all(value.to_string().as_bytes()).unwrap();
    }

    fn fixture(active: bool) -> (TempDir, PathBuf, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".local/share/claude-swap");
        dir(&root);
        write(
            &root.join("sequence.json"),
            json!({
                "activeAccountNumber": if active { 5 } else { 1 },
                "accounts": {"5": {"email": EMAIL, "uuid": "acct", "organizationUuid": "org"}}
            }),
        );
        let profile = if active {
            home.path().join(".claude")
        } else {
            root.join("sessions").join(NAME)
        };
        dir(&profile);
        let owner = if active { home.path() } else { &profile };
        write(
            &owner.join(".claude.json"),
            json!({
                "oauthAccount": {"emailAddress": EMAIL, "accountUuid": "acct", "organizationUuid": "org"}
            }),
        );
        write(&profile.join(".credentials.json"), json!({"dummy":true}));
        (home, root, profile)
    }

    #[test]
    fn selects_only_named_profile_and_supports_xdg() {
        let (home, root, profile) = fixture(false);
        let resolve = |xdg| select(5, home.path(), xdg, true).unwrap();
        let selection = resolve(None);
        assert_eq!(selection.file, profile.join(".credentials.json"));
        assert_eq!(selection.account, "acct");
        assert_eq!(selection.organization, "org");
        assert!(selection == resolve(Some(OsStr::new("relative"))));
        let data = home.path().join("custom");
        dir(&data);
        let moved = data.join("claude-swap");
        fs::rename(root, &moved).unwrap();
        assert_eq!(resolve(Some(data.as_os_str())).root, moved);
        assert_eq!(resolve(Some(OsStr::new("~/custom"))).root, moved);
    }

    #[test]
    fn active_requires_verified_default_without_overrides() {
        let (home, _, profile) = fixture(true);
        assert_eq!(
            select(5, home.path(), None, false).unwrap().file,
            profile.join(".credentials.json")
        );
        assert!(select(5, home.path(), None, true).is_err());
        let identity = home.path().join(".claude.json");
        for field in ["emailAddress", "accountUuid", "organizationUuid"] {
            let mut value = metadata_json(&identity).unwrap();
            let original = value.clone();
            value["oauthAccount"][field] = json!("other");
            write(&identity, value);
            assert!(select(5, home.path(), None, false).is_err());
            write(&identity, original);
        }
        fs::remove_file(identity).unwrap();
        assert!(select(5, home.path(), None, false).is_err());
    }

    #[test]
    fn unicode_slot_requires_one_candidate_and_matching_identity() {
        let (home, root, profile) = fixture(false);
        let pick = || select(5, home.path(), None, false);
        let email = "first.élise@example.org";
        let index = root.join("sequence.json");
        let mut row = metadata_json(&index).unwrap();
        row["accounts"]["5"]["email"] = json!(email);
        write(&index, row);
        let candidate = root.join("sessions/5-first._lise_example.org");
        fs::rename(profile, &candidate).unwrap();
        assert!(pick().is_err());
        let file = candidate.join(".claude.json");
        let mut config = metadata_json(&file).unwrap();
        config["oauthAccount"]["emailAddress"] = json!(email);
        write(&file, config);
        assert!(pick().is_ok());
        dir(&root.join("sessions/5-other"));
        assert!(pick().is_err());
    }

    #[test]
    fn rejects_unknown_non_oauth_and_stale_slots() {
        let (home, root, profile) = fixture(false);
        let pick = |slot| select(slot, home.path(), None, false);
        assert!(pick(0).is_err());
        assert!(pick(4).is_err());
        for marker in [
            profile.join(STALE),
            root.join("sessions").join(format!(".{NAME}{STALE}")),
        ] {
            symlink("dangling", &marker).unwrap();
            assert!(pick(5).is_err());
            fs::remove_file(marker).unwrap();
        }
        let index = root.join("sequence.json");
        let mut value = metadata_json(&index).unwrap();
        value["accounts"]["5"]["kind"] = json!("api_key");
        write(&index, value);
        assert!(pick(5).is_err());
    }

    #[test]
    fn rejects_links_and_oversize_without_disclosing_identity() {
        let (home, root, profile) = fixture(false);
        let pick = || select(5, home.path(), None, false);
        for orig in [
            root.join("sequence.json"),
            profile.join(".claude.json"),
            profile.join(".credentials.json"),
            profile.clone(),
            root.join("sessions"),
        ] {
            let moved = home.path().join("relocated");
            fs::rename(&orig, &moved).unwrap();
            symlink(&moved, &orig).unwrap();
            let msg = format!("{:#}", pick().err().unwrap());
            assert!(!msg.contains(NAME) && !msg.contains(EMAIL));
            fs::remove_file(&orig).unwrap();
            fs::rename(&moved, &orig).unwrap();
        }
        let link = home.path().join("home-link");
        symlink(home.path(), &link).unwrap();
        assert!(select(5, &link, None, false).is_err());
        fs::File::create(profile.join(".claude.json"))
            .unwrap()
            .set_len(MAX_METADATA + 1)
            .unwrap();
        assert!(pick().is_err());
    }
}
