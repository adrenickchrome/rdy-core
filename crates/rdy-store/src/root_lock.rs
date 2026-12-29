//! A project's root lock (D-BHHAH): writer exclusion that lives outside `.rdy`, keyed by the hash
//! of the canonical project root. Every writable open of a project's store takes it and holds it
//! until the handle closes; a daemon takes it when it binds and holds it until its drain ends. A
//! load try-takes it in its target check and is refused while another process holds it. An open
//! that must make a project's run objects holds it while it makes and takes them. So a
//! `.rdy` that is removed or replaced while an old writer lives does not free the project: the
//! start lock and the store lock live inside `.rdy` and go with it, this one does not.
//!
//! Where the lock file lives:
//!
//! - Linux: `$XDG_RUNTIME_DIR/rdy/<hash>.lock`; with `XDG_RUNTIME_DIR` not set, as on macOS,
//!   `/tmp/rdy-<uid>/<hash>.lock`, in the directory private to the user that the short sockets
//!   use (D-YMWEM).
//! - Windows: `%LOCALAPPDATA%\rdy\run\<hash>.lock`.
//!
//! The hash is the project hash of the pipe name (D-FPKPS): BLAKE3 of the canonical root's own
//! bytes on Unix, of its UTF-16LE code units on Windows ([`path_hash_bytes`]).
//!
//! The lock file is never deleted by rdy. A cleaner can unlink it, though, so each taker checks
//! after it locks that the file it holds is the file at the path ([`RootLock::try_take`]): a
//! lock on a file that left its name excludes no one.

use crate::fileid::FileId;
use crate::start_lock::FileLock;
use rdy_model::Hash;
use std::io;
use std::path::{Path, PathBuf};

/// How often a take tries again when the file it locked is not the file at the path any more.
/// After this many tries the lock counts as not held.
pub const IDENTITY_TRIES: u32 = 3;

pub use crate::fileid::path_hash_bytes;

/// The hash that names the project at the canonical path `root`: its pipe on Windows, and its
/// root lock on every platform.
pub fn project_hash(root: &Path) -> Hash {
    Hash::of(&path_hash_bytes(root))
}

/// The project root `root`, canonical: `fs::canonicalize`; for a root that does not exist yet (an
/// init's), the part that exists resolved and the rest as written, which is what `canonicalize`
/// gives once the root is made; else `std::path::absolute`, else as given. Every spelling of one
/// project gives one root lock.
pub fn canonical_root(root: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(root) {
        return c;
    }
    let Ok(abs) = std::path::absolute(root) else {
        return root.to_path_buf();
    };
    let mut base = abs.as_path();
    let mut rest = Vec::new();
    while let (Some(parent), Some(name)) = (base.parent(), base.file_name()) {
        rest.push(name);
        base = parent;
        if let Ok(mut resolved) = std::fs::canonicalize(base) {
            resolved.extend(rest.iter().rev());
            return resolved;
        }
    }
    abs
}

/// Why a directory that rdy keeps private to one user was refused (`ensure_private_dir_as`).
#[cfg(unix)]
#[derive(Debug)]
pub enum PrivateDirError {
    /// Not a directory, a symlink, or a directory of another user: left as it is.
    NotPrivate,
    /// `mkdir`, `lstat` or `chmod` failed.
    Io(io::Error),
}

/// Makes `dir` a directory private to user `uid` (D-YMWEM): creates it with mode 0o700 when it
/// is missing; tightens a directory of `uid` with another mode to 0o700; refuses anything else
/// (a symlink, a file, a directory of another user) with [`PrivateDirError::NotPrivate`], and
/// leaves it as it is. It never follows a symlink.
#[cfg(unix)]
pub fn ensure_private_dir_as(dir: &Path, uid: u32) -> Result<(), PrivateDirError> {
    use crate::pio;
    let m = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            match pio::create_private_dir(dir) {
                Ok(()) => {}
                // another process made it first: check what it made
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(PrivateDirError::Io(e)),
            }
            std::fs::symlink_metadata(dir).map_err(PrivateDirError::Io)?
        }
        Err(e) => return Err(PrivateDirError::Io(e)),
    };
    if !m.is_dir() || pio::owner(&m) != uid {
        return Err(PrivateDirError::NotPrivate);
    }
    // the umask may have narrowed a new directory's mode, and an old one may be open to others
    if !pio::is_private_dir(&m) {
        pio::make_private_dir(dir).map_err(PrivateDirError::Io)?;
    }
    Ok(())
}

/// The directory of root lock files: made private to this user when it is missing.
#[cfg(unix)]
fn lock_dir() -> io::Result<PathBuf> {
    lock_dir_in(runtime_dir().as_deref())
}

/// [`lock_dir`] for the runtime directory `runtime` (`$XDG_RUNTIME_DIR` on Linux): `<runtime>/rdy`,
/// else `/tmp/rdy-<uid>`, the user-only directory of the short sockets (D-YMWEM).
#[cfg(unix)]
#[doc(hidden)]
pub fn lock_dir_in(runtime: Option<&Path>) -> io::Result<PathBuf> {
    let dir = match runtime {
        Some(runtime) => runtime.join("rdy"),
        None => Path::new("/tmp").join(format!("rdy-{}", crate::pio::own_uid())),
    };
    let uid = crate::pio::own_uid();
    match ensure_private_dir_as(&dir, uid) {
        Ok(()) => Ok(dir),
        Err(PrivateDirError::NotPrivate) => Err(io::Error::other(format!(
            "{} is not a private directory of this user, so rdy cannot put the project's root lock there{}",
            dir.display(),
            lock_dir_fix(runtime, uid)
        ))),
        Err(PrivateDirError::Io(e)) => Err(io::Error::new(
            e.kind(),
            format!(
                "could not prepare {} for the project's root lock: {e}{}",
                dir.display(),
                lock_dir_fix(runtime, uid)
            ),
        )),
    }
}

/// The hint that ends the refusal of a lock directory that cannot be made or used: on Linux with
/// `XDG_RUNTIME_DIR` set (`runtime`) it names the variable, since that is where the directory
/// came from, and says how to move the lock.
#[cfg(unix)]
fn lock_dir_fix(runtime: Option<&Path>, uid: u32) -> String {
    match runtime {
        Some(runtime) => format!(
            " (XDG_RUNTIME_DIR is set to {}; make it a directory you own, or unset it so rdy uses /tmp/rdy-{uid})",
            runtime.display()
        ),
        None => {
            format!(" (check that /tmp/rdy-{uid} is a directory you own, not a link or a file)")
        }
    }
}

/// `$XDG_RUNTIME_DIR` on Linux, when it is set to an absolute path.
#[cfg(unix)]
fn runtime_dir() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// The directory of root lock files, `%LOCALAPPDATA%\rdy\run`: each missing level is made private
/// to this account.
#[cfg(windows)]
fn lock_dir() -> io::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "LOCALAPPDATA is not set, so rdy cannot put the project's root lock anywhere",
            )
        })?;
    let rdy = base.join("rdy");
    let run = rdy.join("run");
    for dir in [&rdy, &run] {
        match std::fs::symlink_metadata(dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "{} is not a directory, so rdy cannot put the project's root lock there",
                    dir.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match crate::pio::create_private_dir(dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(run)
}

/// The path of the root lock of the project at the canonical root `root`. Makes the directory
/// that holds it when it is missing; the file itself is made by the take.
pub fn lock_path(root: &Path) -> io::Result<PathBuf> {
    Ok(lock_dir()?.join(format!("{}.lock", project_hash(root))))
}

/// A project's root lock, held. It is released when this drops; the file stays.
pub struct RootLock {
    lock: FileLock,
    path: PathBuf,
}

impl RootLock {
    /// One try at the root lock of the project at the canonical root `root`. `Ok(None)` when
    /// another holder has it, and when the file keeps leaving its name between the open and the
    /// check ([`IDENTITY_TRIES`] tries): a lock on a file that is no longer the file at the path
    /// excludes no one, so it is not taken. Never waits.
    pub fn try_take(root: &Path) -> io::Result<Option<RootLock>> {
        let path = lock_path(root)?;
        for _ in 0..IDENTITY_TRIES {
            let Some(lock) = FileLock::try_take(&path)? else {
                return Ok(None);
            };
            if lock.is_at(&path) {
                return Ok(Some(RootLock { lock, path }));
            }
        }
        Ok(None)
    }

    /// The lock file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the held file is the file at the lock's path now. False once a cleaner has
    /// unlinked or replaced it.
    pub fn is_current(&self) -> bool {
        self.lock.is_at(&self.path)
    }

    /// The identity of the held file.
    pub fn file_id(&self) -> io::Result<FileId> {
        FileId::of_file(self.lock.file())
    }
}
