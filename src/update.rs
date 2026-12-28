//! Explicit host-only updates. Delegate private repository authentication to gh.
//! Only the current executable is replaced. The source tree and run state are untouched.
use crate::state::uid;
use anyhow::{ensure, Context, Result};
use ring::digest::{digest, SHA256};
use serde::Deserialize;
use std::{
    env,
    fmt::Write as _,
    fs::{self, File, Permissions},
    io::{Read, Write},
    os::unix::{fs::MetadataExt, fs::PermissionsExt, io::AsRawFd},
    path::Path,
    process::{Command, Stdio},
};
use tempfile::Builder;

const REPO: &str = "sheepy928/hpcbox";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_BINARY: u64 = 64 * 1024 * 1024;

#[derive(clap::Args)]
#[command(
    after_help = "Requires gh logged into github.com with read access to sheepy928/hpcbox. Verifies the GitHub asset digest and the candidate's version before atomic replacement."
)]
pub struct Args {
    /// Only query the latest stable release. Do not download or replace the executable.
    #[arg(long, conflicts_with = "force")]
    check: bool,
    /// Reinstall the current version as well. Never downgrade.
    #[arg(long)]
    force: bool,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    id: u64,
    size: u64,
    digest: Option<String>,
}

// Stable release tags have exactly three decimal components. Compare numerically.
fn version(s: &str) -> Result<[u64; 3]> {
    let mut fields = s.split('.');
    let mut result = [0; 3];
    for n in &mut result {
        let field = fields.next().context("expected a stable X.Y.Z version")?;
        *n = field.parse().context("invalid release version")?;
        ensure!(field == n.to_string(), "invalid release version");
    }
    ensure!(fields.next().is_none(), "invalid release version");
    Ok(result)
}

// Always address github.com and an asset ID in the fixed repository. No
// download URLs, user credentials or shell fragments come from the checkout.
fn github(asset: Option<&Asset>) -> Result<Vec<u8>> {
    let mut cmd = Command::new("gh");
    cmd.args(["api", "--hostname", "github.com"])
        .env("GH_PROMPT_DISABLED", "1")
        .env_remove("GH_DEBUG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let limit = if let Some(a) = asset {
        cmd.arg(format!("repos/{REPO}/releases/assets/{}", a.id))
            .args(["-H", "Accept: application/octet-stream"]);
        a.size
    } else {
        cmd.arg(format!("repos/{REPO}/releases/latest"));
        2 * 1024 * 1024
    };
    let mut child = cmd
        .spawn()
        .context("cannot run gh, install the GitHub CLI on the host")?;
    let mut data = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(limit + 1)
        .read_to_end(&mut data);
    if read.is_err() || data.len() as u64 > limit {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    ensure!(data.len() as u64 <= limit, "oversized GitHub response");
    ensure!(status.success(), "GitHub download failed. Check gh auth status, access to {REPO}, network connectivity and availability of a published release");
    Ok(data)
}

fn install(asset: &Asset, target: &str, expected: &str) -> Result<()> {
    let exe = env::current_exe()?;
    let parent = exe.parent().context("no executable directory")?;
    let dir = File::open(parent)?;
    let d = dir.metadata()?;
    ensure!(
        d.uid() == uid() && d.mode() & 0o022 == 0,
        "install in an owned directory without shared write access"
    );
    // SAFETY: dir remains open across download, validation and rename.
    if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error()).context("cannot lock installation directory");
    }
    let running = fs::metadata("/proc/self/exe")?;
    ensure!(
        running.uid() == uid() && running.nlink() == 1 && running.mode() & 0o6022 == 0,
        "expected an owned, unprivileged, single-link executable without shared write access"
    );
    let bytes = github(Some(asset))?;
    ensure!(
        bytes.len() as u64 == asset.size,
        "incomplete release download"
    );
    let mut hash = String::with_capacity(64);
    for byte in digest(&SHA256, &bytes).as_ref() {
        write!(hash, "{byte:02x}")?;
    }
    ensure!(
        hash.eq_ignore_ascii_case(expected),
        "release SHA-256 mismatch"
    );

    // A sibling permits an atomic rename even if /tmp is on a different device.
    let mut tmp = Builder::new()
        .prefix(".hpcbox-update-")
        .tempfile_in(parent)?;
    tmp.write_all(&bytes)?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(running.mode() & 0o777))?;
    tmp.as_file().sync_all()?;
    let path = tmp.into_temp_path(); // close the writer before executing the candidate
    let probe = Command::new(&path)
        .env_clear()
        .arg("--version")
        .output()
        .context("cannot run the downloaded Linux binary")?;
    ensure!(
        probe.status.success()
            && String::from_utf8_lossy(&probe.stdout).trim() == format!("hpcbox {target}"),
        "downloaded executable did not report the expected hpcbox version"
    );
    let current = exe.symlink_metadata()?;
    ensure!(
        (current.dev(), current.ino()) == (running.dev(), running.ino()),
        "installation changed during update"
    );
    path.persist(&exe)
        .map_err(|e| e.error)
        .context("cannot replace hpcbox")?;
    dir.sync_all()
        .context("installed hpcbox but could not sync its directory")?;
    println!("Installed hpcbox {target} at {}", exe.display());
    Ok(())
}

pub fn run(args: Args) -> Result<()> {
    ensure!(
        !Path::new("/box/init.json").exists(),
        "run update on the host"
    );
    let release: Release =
        serde_json::from_slice(&github(None)?).context("invalid GitHub release metadata")?;
    ensure!(
        !release.draft && !release.prerelease,
        "expected a stable release"
    );
    let target = release
        .tag_name
        .strip_prefix('v')
        .context("expected a vX.Y.Z release")?;
    let latest = version(target)?;
    let current = version(VERSION)?;
    let name = format!("hpcbox-linux-{}", env::consts::ARCH);
    let mut matching = release.assets.iter().filter(|a| a.name == name);
    let asset = matching
        .next()
        .with_context(|| format!("missing {name} release asset"))?;
    ensure!(
        matching.next().is_none()
            && asset.state == "uploaded"
            && asset.id > 0
            && (1..=MAX_BINARY).contains(&asset.size),
        "invalid or ambiguous {name} release asset"
    );
    let hash = asset
        .digest
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("missing or invalid GitHub SHA-256 digest")?;
    println!("hpcbox {VERSION} installed, latest release {target}");
    if latest < current {
        println!("Local version is newer. Skipping downgrade.");
    } else if latest == current && !args.force {
        println!("Already up to date.");
    } else if args.check {
        println!("Update available. Run hpcbox update to install.");
    } else {
        install(asset, target, hash)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_compare_stable_versions() {
        assert!(version("0.10.0").unwrap() > version("0.9.11").unwrap());
        for bad in ["", "1.0", "1.2.3.4", "1.2.3-rc.1", "01.2.3", "1.2.+3"] {
            assert!(version(bad).is_err());
        }
    }
}
