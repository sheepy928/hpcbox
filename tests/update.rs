//! Invoke a disposable copy of the actual CLI. Its only PATH entry contains
//! a fake gh, so mistakes cannot use a developer's login or contact GitHub.
#![cfg(target_arch = "x86_64")]

use ring::digest::{digest, SHA256};
use serde_json::{json, Value};
use std::{
    fmt::Write,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    process::Command,
};
use tempfile::TempDir;

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const NEW: &str = "999.0.0";
const GH: &str = r#"#!/bin/sh
set -eu
dir=${0%/*}
test "$1" = api
for arg do
    case "${arg#/}" in
        repos/sheepy928/hpcbox/releases/latest) file=release ;;
        repos/sheepy928/hpcbox/releases/assets/42) file=asset ;;
        *) continue ;;
    esac
    echo "$file" >> "$dir/calls"
    exec /bin/cat "$dir/$file"
done
exit 2
"#;

struct Install(TempDir);

impl Install {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let gh = tmp.path().join("gh");
        fs::write(&gh, GH).unwrap();
        fs::set_permissions(gh, fs::Permissions::from_mode(0o700)).unwrap();
        let bin = tmp.path().join("hpcbox");
        fs::copy(env!("CARGO_BIN_EXE_hpcbox"), &bin).unwrap();
        fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();
        Self(tmp)
    }

    fn inode(&self) -> u64 {
        self.0.path().join("hpcbox").metadata().unwrap().ino()
    }

    fn release(&self, version: &str) -> Value {
        let body =
            format!("#!/bin/sh\ntest \"$1\" = --version || exit 2\necho 'hpcbox {version}'\n");
        fs::write(self.0.path().join("asset"), &body).unwrap();
        let mut hash = String::from("sha256:");
        for byte in digest(&SHA256, body.as_bytes()).as_ref() {
            write!(hash, "{byte:02x}").unwrap();
        }
        json!({
            "tag_name": format!("v{version}"), "draft": false, "prerelease": false,
            "assets": [{"name": "hpcbox-linux-x86_64", "state": "uploaded",
                        "id": 42, "size": body.len(), "digest": hash}]
        })
    }

    fn run(&self, release: &Value, args: &[&str], code: i32, calls: &[&str]) {
        let dir = self.0.path();
        // Missing metadata makes the stub exit with a transport error.
        if !release.is_null() {
            fs::write(dir.join("release"), release.to_string()).unwrap();
        }
        fs::write(dir.join("calls"), "").unwrap();
        let out = Command::new(dir.join("hpcbox"))
            .env_clear()
            .env("PATH", dir)
            .current_dir(dir)
            .arg("update")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let log = fs::read_to_string(dir.join("calls")).unwrap();
        assert_eq!(log.lines().collect::<Vec<_>>(), calls, "{out:?}");
    }
}

#[test]
fn check_is_read_only_and_update_replaces_executable_atomically() {
    let app = Install::new();
    let original = app.inode();
    let release = app.release(NEW);
    app.run(&release, &["--check"], 0, &["release"]);
    assert_eq!(app.inode(), original);
    app.run(&release, &[], 0, &["release", "asset"]);
    assert_ne!(app.inode(), original);
    let out = Command::new(app.0.path().join("hpcbox"))
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(out.stdout, format!("hpcbox {NEW}\n").as_bytes());
}

#[test]
fn reinstall_requires_force_and_never_downgrades() {
    let app = Install::new();
    let original = app.inode();
    app.run(&app.release("0.0.0"), &["--force"], 0, &["release"]);
    let same = app.release(CURRENT);
    app.run(&same, &[], 0, &["release"]);
    assert_eq!(app.inode(), original);
    app.run(&same, &["--force"], 0, &["release", "asset"]);
    assert_ne!(app.inode(), original);
}

#[test]
fn failures_leave_the_installed_binary_intact() {
    let app = Install::new();
    let original = app.inode();
    app.run(&Value::Null, &[], 125, &["release"]);
    let mut missing = app.release(NEW);
    missing["assets"] = json!([]);
    app.run(&missing, &[], 125, &["release"]);
    let truncated = app.release(NEW);
    fs::write(app.0.path().join("asset"), "partial").unwrap();
    app.run(&truncated, &[], 125, &["release", "asset"]);
    let mut missing_digest = app.release(NEW);
    missing_digest["assets"][0]["digest"] = Value::Null;
    app.run(&missing_digest, &[], 125, &["release"]);
    let mut bad_hash = app.release(NEW);
    bad_hash["assets"][0]["digest"] = json!(format!("sha256:{}", "0".repeat(64)));
    app.run(&bad_hash, &[], 125, &["release", "asset"]);
    let mut wrong_version = app.release(CURRENT);
    wrong_version["tag_name"] = json!(format!("v{NEW}"));
    app.run(&wrong_version, &[], 125, &["release", "asset"]);
    assert_eq!(app.inode(), original);
    app.run(&app.release(CURRENT), &[], 0, &["release"]);
}
