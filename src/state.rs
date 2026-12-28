use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{
        self,
        ErrorKind::{NotFound, WouldBlock},
        Write,
    },
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process, thread,
    time::Duration,
};
use tempfile::{Builder, NamedTempFile};

const MARKER: &str = "hpcbox-state-v1";
const LOCK: &str = "lock";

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

/// A private directory on the node's own disk. Dropping it also removes
/// whatever a guest left in it.
pub struct Temporary {
    path: PathBuf,
    dir: File,
}

pub fn temporary() -> Result<Temporary> {
    let new = Builder::new()
        .prefix("hpcbox-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let dir = File::open(new.path())?;
    // systemd-tmpfiles removes old files from /tmp, but not from a locked directory.
    let _ = lock_file(&dir, false);
    Ok(Temporary {
        path: new.keep(),
        dir,
    })
}

impl Temporary {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        // A guest's last processes can keep writing for a moment after Bubblewrap ends.
        for _ in 0..20 {
            let _ = empty(&self.dir);
            let _ = fs::remove_dir(&self.path);
            if !self.path.exists() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = writeln!(
            io::stderr(),
            "hpcbox: cannot remove {}",
            self.path.display()
        );
    }
}

/// Remove everything that can be removed from a directory.
fn empty(top: &File) -> io::Result<()> {
    let top = writable(top)?;
    let (mut moved, mut progress) = (0, true);
    while progress {
        progress = false;
        for entry in fs::read_dir(&top)? {
            progress |= remove(&entry?.path(), &top, &mut moved).is_ok();
        }
    }
    Ok(())
}

/// Remove a file or directory, but move nested directories up to `top` for later.
/// A guest chose the depth, so recursion could exhaust the stack or open files.
/// Go through open directories: a guest process that is still ending could swap a
/// name for a link to one of the user's directories.
fn remove(path: &Path, top: &Path, moved: &mut u64) -> io::Result<()> {
    if fs::remove_file(path).is_ok() {
        return Ok(());
    }
    let dir = open_dir(path)?;
    for child in fs::read_dir(writable(&dir)?)? {
        let child = child?.path();
        if fs::remove_file(&child).is_ok() || fs::remove_dir(&child).is_ok() {
            continue;
        }
        // Moving a directory takes write access to it.
        writable(&open_dir(&child)?)?;
        let mut free = top.join(format!("hpcbox-{moved}"));
        while free.symlink_metadata().is_ok() {
            *moved += 1;
            free = top.join(format!("hpcbox-{moved}"));
        }
        fs::rename(child, free)?;
    }
    fs::remove_dir(path)
}

fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// Give the user access to an open directory and return a path that stays with it.
fn writable(dir: &File) -> io::Result<PathBuf> {
    let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    Ok(path)
}

/// Take a lock without waiting. It lasts until the file is closed.
pub fn lock_file(file: &File, exclusive: bool) -> io::Result<()> {
    let kind = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    // SAFETY: the descriptor stays open for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), kind | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Exclude other hpcbox processes from a directory on every node that mounts it.
/// NFS keeps a lock on the directory itself local to one node. The lock that
/// counts is therefore on a regular file in it, opened for writing. The lock on
/// the directory only excludes hpcbox 0.4.0 and older on the same node.
pub fn lock_dir(dir: &Path, name: &str, exclusive: bool) -> io::Result<Vec<File>> {
    let mut locks = vec![File::open(dir)?];
    let path = dir.join(name);
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options
        .clone()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path);
    let file = match file {
        // A reader may have no write access here, or no space for a new file. A lock
        // that somebody else created still counts for it.
        Err(_) if !exclusive => match options.open(&path) {
            Err(e) if e.kind() == NotFound => None,
            file => Some(file?),
        },
        file => Some(file?),
    };
    if let Some(file) = file {
        let m = file.metadata()?;
        if !m.is_file() || m.uid() != uid() || m.nlink() != 1 {
            return Err(io::Error::other(format!("invalid lock file {name}")));
        }
        locks.push(file);
    }
    for file in &locks {
        lock_file(file, exclusive)?;
    }
    Ok(locks)
}

/// A single owner serializes all admission decisions, including across sessions.
/// Neither this directory nor its lock is ever bound into a sandbox.
pub struct State {
    pub root: PathBuf,
    _lock: Vec<File>,
    _temporary: Option<Temporary>,
}

impl State {
    pub fn open(path: Option<&Path>, create: bool) -> Result<Self> {
        let (p, tmp) = match path {
            Some(path) => (path.to_path_buf(), None),
            None => {
                let tmp = temporary()?;
                (tmp.path().join("state"), Some(tmp))
            }
        };
        if !create {
            ensure!(p.is_dir(), "no existing sandbox state at {}", p.display());
        }
        private_dir(&p)?;
        let root = p.canonicalize()?;
        let marker = root.join(MARKER);
        let is_new = || -> Result<bool> {
            let empty =
                fs::read_dir(&root)?.all(|entry| entry.is_ok_and(|e| e.file_name() == LOCK));
            // Look for the marker last. Another process may be adding it right now.
            if marker.try_exists()? {
                return Ok(false);
            }
            ensure!(
                create && empty,
                "state must be empty or an existing hpcbox state directory"
            );
            Ok(true)
        };
        // Check before adding a lock file, so that a mistyped directory stays
        // untouched. Only the second answer, under the lock, is reliable.
        is_new()?;
        let lock = lock_dir(&root, LOCK, true).map_err(|e| {
            let text = if e.kind() == WouldBlock {
                let holder = fs::read_to_string(root.join(LOCK)).unwrap_or_default();
                let holder = match holder.trim() {
                    "" => String::new(),
                    who => format!(", last taken by {who}"),
                };
                format!("state {} is busy{holder}", root.display())
            } else {
                format!("cannot lock state {}", root.display())
            };
            anyhow::Error::new(e).context(text)
        })?;
        // Only a hint for the message above. The lock itself decides.
        let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        if let Some(mut file) = lock.last() {
            let _ = file.set_len(0);
            let _ = writeln!(file, "pid {} on {}", process::id(), host.trim());
        }
        if is_new()? {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_directories_stay_locked() {
        let tmp = temporary().unwrap();
        let other = File::open(tmp.path()).unwrap();
        assert_eq!(lock_file(&other, true).unwrap_err().kind(), WouldBlock);
    }
}
