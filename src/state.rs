use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs::{self, File},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use tempfile::{Builder, NamedTempFile, TempDir};

const MARKER: &str = "hpcbox-state-v1";

pub fn uid() -> u32 {
    // SAFETY: these system calls have no arguments or error cases.
    unsafe { libc::geteuid() }
}

pub fn gid() -> u32 {
    // SAFETY: getegid has no arguments or error cases.
    unsafe { libc::getegid() }
}

pub fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_dir() && m.uid() == uid() && m.mode() & 0o077 == 0,
        "{} must be a real directory owned by you, mode 0700",
        path.display()
    );
    Ok(())
}

pub fn temporary() -> Result<TempDir> {
    let dir = Builder::new()
        .prefix("hpcbox-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    Ok(dir)
}

/// A single owner serializes all admission decisions, including across sessions.
/// Neither this directory nor its lock is ever bound into a sandbox.
pub struct State {
    pub root: PathBuf,
    _lock: File,
    _temporary: Option<TempDir>,
}

impl State {
    pub fn open(path: Option<&Path>, create: bool) -> Result<Self> {
        let tmp = if path.is_none() {
            Some(temporary()?)
        } else {
            None
        };
        let p = path.unwrap_or_else(|| tmp.as_ref().unwrap().path());
        if !create {
            ensure!(p.is_dir(), "no existing sandbox state at {}", p.display());
        }
        private_dir(p)?;
        let root = p.canonicalize()?;
        let lock = File::open(&root)?;
        // SAFETY: lock owns this live file descriptor for the entire session.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            bail!(
                "state {} is busy or cannot be locked: {}",
                root.display(),
                std::io::Error::last_os_error()
            );
        }
        let marker = root.join(MARKER);
        if !marker.try_exists()? {
            ensure!(
                create && fs::read_dir(&root)?.next().is_none(),
                "state must be empty or an existing hpcbox state directory"
            );
            File::create_new(&marker)?;
        }
        private_dir(&root.join("home"))?;
        Ok(Self {
            root,
            _lock: lock,
            _temporary: tmp,
        })
    }
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_reader(
        File::open(path).with_context(|| format!("opening {}", path.display()))?,
    )
    .with_context(|| format!("invalid state at {}", path.display()))
}

/// Durable replace, with the temporary file in the same protected directory.
pub fn store_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let dir = path.parent().context("missing state parent")?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, value)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}
