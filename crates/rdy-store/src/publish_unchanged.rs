//! Publishing a file only if it is unchanged (FAC-1169, ISSUE-2164, ISSUE-756): a person's
//! editor saves a file by renaming a staged file over it. A tool that read the file, built new
//! bytes from what it read and then renamed its own file over the name destroys a save that
//! landed in between, with no way back. These calls publish the new bytes only while the file
//! is still the one that was read, and a save that lands at the last moment is kept.
//!
//! The caller reads the file with [`Seen::read`], which keeps the file open (on Unix), so the
//! identity of what was read cannot be reused by another file while the call runs.
//!
//! - Replace, on Linux and macOS: the new bytes go to a temp file (written, mode set, fsynced),
//!   the file is checked once more, and then the temp file and the name are swapped as one step
//!   (`renameat2(RENAME_EXCHANGE)`, `renameatx_np(RENAME_SWAP)`): the name is never missing, and
//!   the displaced file waits at the temp name. When it is the file that was read (identity,
//!   then content), the directory is fsynced and the displaced file is removed: [`Published::Done`].
//!   Otherwise the swap is made again, so that what stood there stands again, and the result is
//!   [`Published::Changed`]. A save that lands between the two swaps is swapped back too, three
//!   swaps at most; a file that this call did not verify is never removed, and is not left at the
//!   temp name either: it is moved aside to `.<name>.rdy-<pid>-a<n>.tmp`. When the displaced
//!   file cannot be read (a link, say), it is swapped back all the same.
//! - Remove, on Linux and macOS: the name is renamed aside, the file is checked, and then it is
//!   removed; a file that is not the one that was read is put back with a no-replace rename, and
//!   when a newer save already stands at the name, that save stays and the file stays aside.
//! - Create, on Linux and macOS: the new file is staged under a temp name and moved to the name
//!   with a no-replace rename, never over a file that appeared after the read.
//! - A file system that refuses the swap or the no-replace rename (`EINVAL`, `ENOSYS`,
//!   `ENOTSUP`), and every other Unix system, get the check and then the plain rename (or
//!   removal): a save that lands between the two is not kept.
//! - Windows: no change by ruling. A replace and a remove are the check and then the rename or
//!   removal, a create writes the new file at its name, and [`replace_path_if_unchanged`] and
//!   [`create_path_if_absent`] are [`crate::fsutil::write_durable`].
//!
//! The caller owns neither the temp file nor the displaced file after a call: every call cleans up
//! after itself, except for the one file that it did not verify (see above).

use crate::fileid::FileId;
use crate::pio;
use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions};
use std::io::{self, Read, Write};
use std::path::Path;

/// How many swaps a replace makes to put back a file that it displaced and did not verify.
#[cfg(unix)]
const MAX_SWAPS: usize = 3;

/// The result of a publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Published {
    /// The new bytes (or the removal) took the file's place.
    Done,
    /// The file is not the one that was read, or one stands where none did. It is as someone else
    /// left it, and nothing was published.
    Changed,
}

/// A file as the caller read it: its identity, its bytes (`None` when over the limit, so not
/// read in full) and its permissions. On Unix it keeps the file open.
pub struct Seen {
    id: FileId,
    bytes: Option<Vec<u8>>,
    permissions: Permissions,
    /// Held so that no other file takes this file's identity while a call runs.
    #[cfg(unix)]
    _held: File,
}

impl Seen {
    /// Reads the regular file `name` of the open directory `dir`, never through a link, up to
    /// `limit` bytes; a larger file is not read in full. A file that is not a regular file is
    /// `InvalidInput`; a link is an error that [`pio::is_link_refusal`] accepts.
    pub fn read(dir: &File, name: &OsStr, limit: u64) -> io::Result<Seen> {
        let f = pio::open_read_at(dir, name)?;
        let meta = f.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let id = FileId::of_file(&f)?;
        let bytes = read_up_to(&f, meta.len(), limit)?;
        Ok(Seen {
            id,
            bytes,
            permissions: meta.permissions(),
            #[cfg(unix)]
            _held: f,
        })
    }

    /// As [`Seen::read`], for the file at `path` (its folder is opened once; links in the folder's
    /// own path are followed).
    pub fn read_path(path: &Path, limit: u64) -> io::Result<Seen> {
        let (dir, name) = crate::fsutil::open_parent(path)?;
        Seen::read(&dir, name, limit)
    }

    /// The file's bytes, `None` when it was over the limit.
    pub fn bytes(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }

    /// The file's permissions when it was read.
    pub fn permissions(&self) -> &Permissions {
        &self.permissions
    }

    /// Whether the file `name` of `dir` is this file still: the same identity, then the same
    /// bytes.
    pub fn is_at(&self, dir: &File, name: &OsStr) -> bool {
        let Ok(f) = pio::open_read_at(dir, name) else {
            return false;
        };
        let Ok(meta) = f.metadata() else {
            return false;
        };
        if !meta.is_file() || !FileId::of_file(&f).is_ok_and(|id| id == self.id) {
            return false;
        }
        let limit = self.bytes.as_ref().map_or(0, Vec::len) as u64;
        read_up_to(&f, meta.len(), limit).is_ok_and(|now| now == self.bytes)
    }

    /// Whether the file `name` of `dir` has this file's identity (nothing is read).
    #[cfg(unix)]
    fn same_id_at(&self, dir: &File, name: &OsStr) -> bool {
        id_at(dir, name).is_ok_and(|id| id == self.id)
    }
}

/// The bytes of `f`, of length `len`, when they are at most `limit`; `None` for a larger file.
fn read_up_to(f: &File, len: u64, limit: u64) -> io::Result<Option<Vec<u8>>> {
    if len > limit {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    f.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

/// The identity of the entry `name` of `dir`, never through a link.
#[cfg(unix)]
fn id_at(dir: &File, name: &OsStr) -> io::Result<FileId> {
    FileId::of_file(&pio::open_read_at(dir, name)?)
}

/// One entry of an open directory, and the temp name beside it.
pub struct Entry<'a> {
    /// The open directory.
    pub dir: &'a File,
    /// The directory's path: it names the directory in an error and for the sync recorder.
    pub dir_path: &'a Path,
    /// The entry that is published.
    pub name: &'a OsStr,
    /// A name in `dir` for the staged file, and for the file that is set aside. It is this
    /// call's: whatever stands there is not this call's to keep, but a stray is never replaced.
    pub temp: &'a OsStr,
}

impl Entry<'_> {
    fn path(&self) -> std::path::PathBuf {
        self.dir_path.join(self.name)
    }

    fn drop_temp(&self) {
        let _ = pio::remove_file_at(self.dir, self.temp);
    }
}

/// The caller's own steps inside a publication, for the test hooks of a host.
pub struct Moments<'a> {
    /// Run once the new bytes are staged and before the file is checked.
    pub publishing: &'a dyn Fn(),
    /// Run once the new bytes are durable; an error fails the call and cleans up.
    pub injected: &'a dyn Fn() -> io::Result<()>,
}

/// The hook of [`before_swap_for_tests`].
type SwapHook = Box<dyn FnMut(&Path)>;

thread_local! {
    static BEFORE_SWAP: RefCell<Option<SwapHook>> = const { RefCell::new(None) };
}

/// Test hook: on this thread, `f` runs with the path of the entry just before a publication
/// swaps, renames or removes it, after the last check: the moment an editor's save is lost
/// without this module. None removes it.
#[doc(hidden)]
pub fn before_swap_for_tests(f: Option<SwapHook>) {
    BEFORE_SWAP.with(|h| *h.borrow_mut() = f);
}

fn before_swap(e: &Entry<'_>) {
    let taken = BEFORE_SWAP.with(|h| h.borrow_mut().take());
    if let Some(mut f) = taken {
        f(&e.path());
        BEFORE_SWAP.with(|h| {
            let mut slot = h.borrow_mut();
            if slot.is_none() {
                *slot = Some(f);
            }
        });
    }
}

fn write_file(mut f: &File, bytes: &[u8]) -> io::Result<()> {
    f.write_all(bytes)?;
    f.sync_all()
}

/// Replaces the file `e.name`, read as `seen`, with `bytes`, once and only if it is still
/// `seen`. The new file is private (mode 0o600). A conflict leaves the file as someone else left
/// it; a failure leaves it as it was or as someone else left it, and no temp file.
pub fn replace_if_unchanged(
    e: &Entry<'_>,
    seen: &Seen,
    bytes: &[u8],
    moments: &Moments<'_>,
) -> io::Result<Published> {
    let f = pio::create_private_at(e.dir, e.temp)?;
    let written = write_file(&f, bytes).and_then(|()| (moments.injected)());
    // closed before the rename: Windows moves no file this handle keeps open
    #[cfg(not(unix))]
    drop(f);
    if let Err(err) = written {
        e.drop_temp();
        return Err(err);
    }
    (moments.publishing)();
    #[cfg(unix)]
    {
        exchange_publish(e, seen, &f)
    }
    #[cfg(not(unix))]
    {
        rename_publish(e, seen)
    }
}

/// Removes the file `e.name`, read as `seen`, once and only if it is still `seen`. `e.temp` is
/// where the file is set aside while it is checked.
pub fn remove_if_unchanged(
    e: &Entry<'_>,
    seen: &Seen,
    moments: &Moments<'_>,
) -> io::Result<Published> {
    (moments.injected)()?;
    (moments.publishing)();
    #[cfg(unix)]
    {
        aside_publish(e, seen)
    }
    #[cfg(not(unix))]
    {
        unlink_publish(e, seen)
    }
}

/// Creates the file `e.name` with `bytes` only if none stands there. `prepare` is called with
/// the directory and the name of the new file before it is published (a launcher's mode). The
/// new file is private (mode 0o600) until `prepare` says otherwise.
pub fn create_if_absent(
    e: &Entry<'_>,
    bytes: &[u8],
    prepare: &dyn Fn(&File, &OsStr) -> io::Result<()>,
    moments: &Moments<'_>,
) -> io::Result<Published> {
    #[cfg(unix)]
    {
        let f = pio::create_private_at(e.dir, e.temp)?;
        let staged = write_file(&f, bytes)
            .and_then(|()| prepare(e.dir, e.temp))
            .and_then(|()| (moments.injected)());
        drop(f);
        if let Err(err) = staged {
            e.drop_temp();
            return Err(err);
        }
        (moments.publishing)();
        noreplace_publish(e)
    }
    #[cfg(not(unix))]
    {
        // Windows writes the new file at its name
        (moments.publishing)();
        let f = match pio::create_private_at(e.dir, e.name) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                return Ok(Published::Changed);
            }
            Err(err) => return Err(err),
        };
        let made = FileId::of_file(&f);
        let written = write_file(&f, bytes)
            .and_then(|()| prepare(e.dir, e.name))
            .and_then(|()| pio::sync_open_dir(e.dir, e.dir_path))
            .and_then(|()| (moments.injected)());
        // closed before any removal: Windows removes no file this handle keeps open
        drop(f);
        match written {
            Ok(()) => Ok(Published::Done),
            Err(err) => {
                // only the file made here, never a file put in its place
                if let Ok(made) = made
                    && FileId::lstat(&e.path()).is_ok_and(|now| now == made)
                {
                    let _ = pio::remove_file_at(e.dir, e.name);
                }
                Err(err)
            }
        }
    }
}

/// Replaces the file at `path`, read as `seen`, with `bytes`, once and only if it is still
/// `seen`: for `rdy setup`. The new file is staged as `.<name>.tmp` (as
/// [`crate::fsutil::write_durable`] does), gets `perms` (or the mode a new file gets) before any
/// byte is written, and so a file that is not the one that was read never changes its mode.
/// Windows: [`crate::fsutil::write_durable`], then `perms` by path, as before.
pub fn replace_path_if_unchanged(
    path: &Path,
    seen: &Seen,
    bytes: &[u8],
    perms: Option<&Permissions>,
) -> io::Result<Published> {
    #[cfg(unix)]
    {
        let (dir, name) = crate::fsutil::open_parent(path)?;
        let temp = crate::fsutil::temp_name(name);
        let dir_path = crate::fsutil::parent_of(path);
        let e = Entry {
            dir: &dir,
            dir_path,
            name,
            temp: &temp,
        };
        let f = stage_plain(&e, bytes, perms)?;
        let r = exchange_publish(&e, seen, &f);
        if matches!(r, Ok(Published::Done)) {
            crate::fsutil::record(path);
            crate::fsutil::record(dir_path);
        }
        r
    }
    #[cfg(not(unix))]
    {
        let _ = seen;
        crate::fsutil::write_durable(path, bytes)?;
        if let Some(perms) = perms {
            std::fs::set_permissions(path, perms.clone())?;
        }
        Ok(Published::Done)
    }
}

/// Creates the file at `path` with `bytes` only if none stands there: for `rdy setup`. Staged as
/// `.<name>.tmp` as [`replace_path_if_unchanged`] does; the new file gets the mode a new file
/// gets. Windows: [`crate::fsutil::write_durable`].
pub fn create_path_if_absent(path: &Path, bytes: &[u8]) -> io::Result<Published> {
    #[cfg(unix)]
    {
        let (dir, name) = crate::fsutil::open_parent(path)?;
        let temp = crate::fsutil::temp_name(name);
        let dir_path = crate::fsutil::parent_of(path);
        let e = Entry {
            dir: &dir,
            dir_path,
            name,
            temp: &temp,
        };
        drop(stage_plain(&e, bytes, None)?);
        let r = noreplace_publish(&e);
        if matches!(r, Ok(Published::Done)) {
            crate::fsutil::record(path);
            crate::fsutil::record(dir_path);
        }
        r
    }
    #[cfg(not(unix))]
    {
        crate::fsutil::write_durable(path, bytes)?;
        Ok(Published::Done)
    }
}

/// Stages `bytes` as `e.temp`, as [`crate::fsutil::write_durable`] does, except that a file that
/// stands at the temp name is moved aside to a hidden unique name, never removed (a directory
/// there fails the call with an error that names it); the file is created new, never through a link, with the mode a new file gets. `perms`
/// are set before any byte is written. The file is written and fsynced, and returned open.
#[cfg(unix)]
fn stage_plain(e: &Entry<'_>, bytes: &[u8], perms: Option<&Permissions>) -> io::Result<File> {
    // A file at the temp name is not this call's: it may be an editor's save that an earlier
    // call left there, so it is moved aside, never removed. A directory there fails the call.
    match pio::entry_kind_at(e.dir, e.temp) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Ok(pio::EntryKind::Dir) => {
            if let Err(err) = pio::remove_file_at(e.dir, e.temp) {
                return Err(cannot_clear(e, &err));
            }
        }
        Ok(_) => {
            if let Err(err) = move_aside(e) {
                return Err(cannot_clear(e, &err));
            }
        }
        Err(err) => return Err(cannot_clear(e, &err)),
    }
    let f = pio::create_at(e.dir, e.temp)?;
    crate::durable_count::created();
    let staged = (|| {
        if let Some(perms) = perms {
            f.set_permissions(perms.clone())?;
        }
        (&f).write_all(bytes)?;
        crate::durable_count::sync_all(&f)
    })();
    match staged {
        Ok(()) => Ok(f),
        Err(err) => {
            e.drop_temp();
            Err(err)
        }
    }
}

#[cfg(unix)]
fn cannot_clear(e: &Entry<'_>, err: &io::Error) -> io::Error {
    io::Error::new(
        err.kind(),
        format!(
            "cannot remove {} to write through it ({err}); move it aside",
            e.dir_path.join(e.temp).display()
        ),
    )
}

/// Moves whatever stands at `e.temp` to a unique hidden name beside it
/// (`.<name>.rdy-<pid>-a<n>.tmp`), without replacing anything: a file that this call did not
/// verify is kept, never removed, and the temp name never holds it.
#[cfg(unix)]
fn move_aside(e: &Entry<'_>) -> io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _ in 0..16 {
        let mut aside = OsString::from(".");
        aside.push(e.name);
        aside.push(format!(
            ".rdy-{}-a{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        match pio::rename_noreplace_at(e.dir, e.temp, &aside) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) if pio::is_unsupported(&err) => {
                // the check, then the plain rename, to a name that is this call's own
                match pio::entry_kind_at(e.dir, &aside) {
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        return pio::rename_at(e.dir, e.temp, &aside);
                    }
                    Ok(_) => {}
                    Err(err) => return Err(err),
                }
            }
            other => return other,
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// Ends a swap: `e.temp` holds this call's own file (removed) or a file that this call did not
/// verify (moved aside, kept). Nothing is removed that is not the staged file.
#[cfg(unix)]
fn settle_temp(e: &Entry<'_>, ours_id: FileId) {
    match id_at(e.dir, e.temp) {
        Ok(id) if id == ours_id => e.drop_temp(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        // another file, or one that cannot be read (a link, say): keep it
        _ => {
            let _ = move_aside(e);
        }
    }
}

/// The swaps back after a swap that displaced a file that is not the one that was read: what
/// stood at the name when it was swapped must be ours. `ours_id` is the staged file. A file
/// whose identity cannot be read is tracked as unknown (`None`).
#[cfg(unix)]
fn swap_back(e: &Entry<'_>, ours_id: FileId) -> io::Result<Published> {
    let mut at_temp = id_at(e.dir, e.temp).ok();
    let mut put = Some(ours_id);
    for _ in 0..MAX_SWAPS {
        pio::exchange_at(e.dir, e.temp, e.name)?;
        let found = id_at(e.dir, e.temp).ok();
        if found == put {
            // what stood at the name when it was swapped is what this call put there last: no
            // newer save landed meanwhile
            return Ok(Published::Changed);
        }
        // a newer save landed over what this call put there, and the swap put the older file
        // back over it: swap again
        put = at_temp;
        at_temp = found;
    }
    Ok(Published::Changed)
}

/// The check, then the plain rename of the staged file over the name: the publication of a file
/// system without a swap, and of Windows. A save that lands between the two is lost.
fn rename_publish(e: &Entry<'_>, seen: &Seen) -> io::Result<Published> {
    if !seen.is_at(e.dir, e.name) {
        e.drop_temp();
        return Ok(Published::Changed);
    }
    before_swap(e);
    match pio::rename_at(e.dir, e.temp, e.name).and_then(|()| pio::sync_open_dir(e.dir, e.dir_path))
    {
        Ok(()) => Ok(Published::Done),
        Err(err) => {
            e.drop_temp();
            Err(err)
        }
    }
}

/// The check, then the plain removal of the name: the removal on a file system without a
/// no-replace rename, and on Windows.
fn unlink_publish(e: &Entry<'_>, seen: &Seen) -> io::Result<Published> {
    if !seen.is_at(e.dir, e.name) {
        return Ok(Published::Changed);
    }
    before_swap(e);
    pio::remove_file_at(e.dir, e.name).and_then(|()| pio::sync_open_dir(e.dir, e.dir_path))?;
    Ok(Published::Done)
}

/// The swap: see the module doc. `ours` is the staged file, open, at `e.temp`.
#[cfg(unix)]
fn exchange_publish(e: &Entry<'_>, seen: &Seen, ours: &File) -> io::Result<Published> {
    let ours_id = match FileId::of_file(ours) {
        Ok(id) => id,
        Err(err) => {
            e.drop_temp();
            return Err(err);
        }
    };
    if !seen.is_at(e.dir, e.name) || !seen.same_id_at(e.dir, e.name) {
        e.drop_temp();
        return Ok(Published::Changed);
    }
    before_swap(e);
    match pio::exchange_at(e.dir, e.temp, e.name) {
        Ok(()) => {}
        Err(err) if pio::is_unsupported(&err) => return rename_publish(e, seen),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // the file went away since the check
            e.drop_temp();
            return Ok(Published::Changed);
        }
        Err(err) => {
            e.drop_temp();
            return Err(err);
        }
    }
    // the name is ours now, and the temp name holds the file that stood there
    if seen.is_at(e.dir, e.temp) {
        let synced = pio::sync_open_dir(e.dir, e.dir_path);
        // the file that was read, verified: removed, also when the sync failed
        e.drop_temp();
        synced?;
        return Ok(Published::Done);
    }
    // not the file that was read: swap it back, and what returns must be ours. Whatever ends
    // at the temp name and is not ours is kept aside, so that the temp name never holds a file
    // that this call did not verify.
    let swapped = swap_back(e, ours_id);
    settle_temp(e, ours_id);
    let _ = pio::sync_open_dir(e.dir, e.dir_path);
    swapped
}

/// The removal: see the module doc. `e.temp` is where the file is set aside.
#[cfg(unix)]
fn aside_publish(e: &Entry<'_>, seen: &Seen) -> io::Result<Published> {
    if !seen.is_at(e.dir, e.name) || !seen.same_id_at(e.dir, e.name) {
        return Ok(Published::Changed);
    }
    before_swap(e);
    match pio::rename_noreplace_at(e.dir, e.name, e.temp) {
        Ok(()) => {}
        Err(err) if pio::is_unsupported(&err) => return unlink_publish(e, seen),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Published::Changed),
        Err(err) => return Err(err),
    }
    if seen.is_at(e.dir, e.temp) {
        pio::remove_file_at(e.dir, e.temp)?;
        pio::sync_open_dir(e.dir, e.dir_path)?;
        return Ok(Published::Done);
    }
    // not the file that was read: put it back, unless a newer save stands there already
    match pio::rename_noreplace_at(e.dir, e.temp, e.name) {
        Ok(()) => {
            let _ = pio::sync_open_dir(e.dir, e.dir_path);
            Ok(Published::Changed)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(Published::Changed),
        Err(err) => Err(err),
    }
}

/// The creation: see the module doc. The staged file is at `e.temp`, closed.
#[cfg(unix)]
fn noreplace_publish(e: &Entry<'_>) -> io::Result<Published> {
    before_swap(e);
    let moved = match pio::rename_noreplace_at(e.dir, e.temp, e.name) {
        Err(err) if pio::is_unsupported(&err) => {
            // the check, then the plain rename
            match pio::entry_kind_at(e.dir, e.name) {
                Ok(_) => Err(io::Error::from(io::ErrorKind::AlreadyExists)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    pio::rename_at(e.dir, e.temp, e.name)
                }
                Err(err) => Err(err),
            }
        }
        other => other,
    };
    match moved.and_then(|()| pio::sync_open_dir(e.dir, e.dir_path)) {
        Ok(()) => Ok(Published::Done),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            e.drop_temp();
            Ok(Published::Changed)
        }
        Err(err) => {
            e.drop_temp();
            Err(err)
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::pio::{Boundary, DurableStep, on_durable, open_dir};
    use std::fs;
    use std::path::PathBuf;

    /// A folder with one file, and the folder's open handle.
    struct Folder {
        _tmp: tempfile::TempDir,
        path: PathBuf,
        dir: File,
    }

    impl Folder {
        fn with(name: &str, bytes: &[u8]) -> Folder {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().to_path_buf();
            fs::write(path.join(name), bytes).unwrap();
            let dir = open_dir(&path).unwrap();
            Folder {
                _tmp: tmp,
                path,
                dir,
            }
        }

        fn entry<'a>(&'a self, name: &'a str, temp: &'a str) -> Entry<'a> {
            Entry {
                dir: &self.dir,
                dir_path: &self.path,
                name: OsStr::new(name),
                temp: OsStr::new(temp),
            }
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.path)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        fn read(&self, name: &str) -> Vec<u8> {
            fs::read(self.path.join(name)).unwrap()
        }

        /// The bytes of the files that a call moved aside beside `name`.
        fn asides(&self, name: &str) -> Vec<Vec<u8>> {
            let prefix = format!(".{name}.rdy-");
            self.names()
                .iter()
                .filter(|n| n.starts_with(&prefix))
                .map(|n| self.read(n))
                .collect()
        }
    }

    fn editor_saves(dir: &Path, name: &str, bytes: &[u8]) {
        let staged = dir.join(format!(".editor-{}", bytes.len()));
        fs::write(&staged, bytes).unwrap();
        fs::rename(&staged, dir.join(name)).unwrap();
    }

    /// Ends the test hooks of this thread, even when the test fails.
    struct Hooks;

    impl Drop for Hooks {
        fn drop(&mut self) {
            self.drop_now();
        }
    }

    impl Hooks {
        fn drop_now(&self) {
            before_swap_for_tests(None);
            on_durable(None);
        }
    }

    fn seen(f: &Folder, name: &str) -> Seen {
        Seen::read(&f.dir, OsStr::new(name), 1 << 20).unwrap()
    }

    fn quiet<T>(f: impl FnOnce(&Moments<'_>) -> T) -> T {
        f(&Moments {
            publishing: &|| {},
            injected: &|| Ok(()),
        })
    }

    #[test]
    fn replace_publishes_an_unchanged_file_and_leaves_no_temp() {
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| replace_if_unchanged(&e, &old, b"new", m)).unwrap();
        assert_eq!(done, Published::Done);
        assert_eq!(f.read("settings.json"), b"new");
        assert_eq!(f.names(), ["settings.json"]);
    }

    /// The ISSUE-2164 loss: a save that lands after the last check. It stands, the call reports a
    /// change, and the folder holds nothing else.
    #[test]
    fn replace_keeps_a_save_that_lands_after_the_last_check() {
        let _hooks = Hooks;
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        let path = f.path.clone();
        before_swap_for_tests(Some(Box::new(move |_| {
            editor_saves(&path, "settings.json", b"saved by the editor");
        })));
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| replace_if_unchanged(&e, &old, b"new", m)).unwrap();
        assert_eq!(done, Published::Changed);
        assert_eq!(f.read("settings.json"), b"saved by the editor");
        assert_eq!(f.names(), ["settings.json"]);
    }

    /// A save that lands between the swap and the swap back: the newest save stands, and the
    /// older file that this call displaced and could not verify is kept, not removed.
    #[test]
    fn replace_swaps_back_over_a_save_that_lands_between_the_swaps() {
        let _hooks = Hooks;
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        let path = f.path.clone();
        before_swap_for_tests(Some(Box::new({
            let path = path.clone();
            move |_| editor_saves(&path, "settings.json", b"first save")
        })));
        let mut renames = 0;
        on_durable(Some(Box::new(move |step, at| {
            if matches!(step, DurableStep::Rename { .. }) && at == Boundary::After {
                renames += 1;
                if renames == 1 {
                    // the first swap is made: a newer save lands over the file that was put in
                    editor_saves(&path, "settings.json", b"second save, longer");
                }
            }
            Ok(())
        })));
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| replace_if_unchanged(&e, &old, b"new", m)).unwrap();
        assert_eq!(done, Published::Changed);
        assert_eq!(f.read("settings.json"), b"second save, longer");
        // the file this call displaced and did not verify is kept, not at the temp name
        assert_eq!(f.asides("settings.json"), [b"first save".to_vec()]);
        assert_eq!(f.names().len(), 2, "{:?}", f.names());
    }

    /// The newest save, left at setup's shared temp name when the swap-backs run out, is not
    /// removed by the retry that stages its own file there.
    #[test]
    fn replace_never_leaves_an_unverified_file_at_the_temp_name() {
        let _hooks = Hooks;
        let f = Folder::with("AGENTS.md", b"old\n");
        let path = f.path.join("AGENTS.md");
        let old = Seen::read_path(&path, u64::MAX).unwrap();
        let dir = f.path.clone();
        before_swap_for_tests(Some(Box::new({
            let dir = dir.clone();
            move |_| editor_saves(&dir, "AGENTS.md", b"save 1")
        })));
        // an editor save lands after each of the first three swaps
        let mut renames = 0;
        on_durable(Some(Box::new(move |step, at| {
            if matches!(step, DurableStep::Rename { .. }) && at == Boundary::After {
                renames += 1;
                if renames <= 3 {
                    let bytes = format!("save {}, longer {}", renames + 1, "x".repeat(renames));
                    editor_saves(&dir, "AGENTS.md", bytes.as_bytes());
                }
            }
            Ok(())
        })));
        let done = replace_path_if_unchanged(&path, &old, b"stub\nold\n", None).unwrap();
        assert_eq!(done, Published::Changed);
        // the swap-backs ran out: the newest save is not at the shared temp name
        assert!(!f.path.join(".AGENTS.md.tmp").exists(), "{:?}", f.names());
        let newest = b"save 4, longer xxx".to_vec();
        assert!(
            f.asides("AGENTS.md").contains(&newest) || f.read("AGENTS.md") == newest,
            "{:?}",
            f.names()
        );

        // the retry of setup stages its own file at the shared name
        _hooks.drop_now();
        let again = Seen::read_path(&path, u64::MAX).unwrap();
        let done = replace_path_if_unchanged(&path, &again, b"stub\nagain\n", None).unwrap();
        assert_eq!(done, Published::Done);
        assert!(
            f.asides("AGENTS.md").contains(&newest) || f.read("AGENTS.md") == newest,
            "the newest save was removed: {:?}",
            f.names()
        );
        assert!(!f.path.join(".AGENTS.md.tmp").exists());
    }

    /// A stray file at the temp name is moved aside by the staging, not removed.
    #[test]
    fn staging_moves_a_stray_at_the_temp_name_aside() {
        let f = Folder::with("AGENTS.md", b"old\n");
        fs::write(f.path.join(".AGENTS.md.tmp"), b"a save that was left here").unwrap();
        let path = f.path.join("AGENTS.md");
        let old = Seen::read_path(&path, u64::MAX).unwrap();
        let done = replace_path_if_unchanged(&path, &old, b"stub\nold\n", None).unwrap();
        assert_eq!(done, Published::Done);
        assert_eq!(f.read("AGENTS.md"), b"stub\nold\n");
        assert_eq!(
            f.asides("AGENTS.md"),
            [b"a save that was left here".to_vec()]
        );
        assert!(!f.path.join(".AGENTS.md.tmp").exists());
    }

    /// The file that was swapped in cannot be read (a link): it is still swapped back, and the
    /// save stands, as the editor left it.
    #[test]
    fn replace_swaps_back_a_file_whose_identity_cannot_be_read() {
        use std::os::unix::fs::symlink;
        let _hooks = Hooks;
        let f = Folder::with("settings.json", b"old");
        fs::write(f.path.join("real.json"), b"real").unwrap();
        let old = seen(&f, "settings.json");
        let path = f.path.clone();
        before_swap_for_tests(Some(Box::new(move |_| {
            let staged = path.join(".editor-link");
            symlink("real.json", &staged).unwrap();
            fs::rename(&staged, path.join("settings.json")).unwrap();
        })));
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| replace_if_unchanged(&e, &old, b"new", m)).unwrap();
        assert_eq!(done, Published::Changed);
        let meta = fs::symlink_metadata(f.path.join("settings.json")).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!(f.read("real.json"), b"real");
        assert_eq!(f.names(), ["real.json", "settings.json"]);
    }

    /// A failed sync of the directory after a verified swap leaves no file at the temp name.
    #[test]
    fn replace_cleans_the_temp_name_when_the_directory_sync_fails() {
        let _hooks = Hooks;
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        on_durable(Some(Box::new(|step, at| match step {
            DurableStep::Flush(_) if at == Boundary::Before => Err(io::Error::other("injected")),
            _ => Ok(()),
        })));
        let e = f.entry("settings.json", ".settings.json.tmp");
        let err = quiet(|m| replace_if_unchanged(&e, &old, b"new", m)).unwrap_err();
        assert!(err.to_string().contains("injected"), "{err}");
        assert_eq!(f.read("settings.json"), b"new");
        assert_eq!(f.names(), ["settings.json"]);
    }

    #[test]
    fn replace_leaves_a_file_that_changed_in_place() {
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        fs::write(f.path.join("settings.json"), b"edited in place").unwrap();
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| replace_if_unchanged(&e, &old, b"new", m)).unwrap();
        assert_eq!(done, Published::Changed);
        assert_eq!(f.read("settings.json"), b"edited in place");
        assert_eq!(f.names(), ["settings.json"]);
    }

    /// A file system without the swap gets the check and the plain rename.
    #[test]
    fn replace_falls_back_to_a_plain_rename_when_the_swap_is_refused() {
        let _hooks = Hooks;
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        on_durable(Some(Box::new(|step, at| match step {
            DurableStep::Rename { flags, .. } if *flags != 0 && at == Boundary::Before => {
                Err(io::Error::from_raw_os_error(libc::EINVAL))
            }
            _ => Ok(()),
        })));
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| replace_if_unchanged(&e, &old, b"new", m)).unwrap();
        assert_eq!(done, Published::Done);
        assert_eq!(f.read("settings.json"), b"new");
        assert_eq!(f.names(), ["settings.json"]);
    }

    #[test]
    fn a_failed_stage_leaves_the_file_and_no_temp() {
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        let e = f.entry("settings.json", ".settings.json.tmp");
        let m = Moments {
            publishing: &|| {},
            injected: &|| Err(io::Error::other("injected")),
        };
        let err = replace_if_unchanged(&e, &old, b"new", &m).unwrap_err();
        assert_eq!(err.to_string(), "injected");
        assert_eq!(f.read("settings.json"), b"old");
        assert_eq!(f.names(), ["settings.json"]);
    }

    #[test]
    fn create_refuses_a_file_that_appeared_after_the_read() {
        let _hooks = Hooks;
        let f = Folder::with("other", b"x");
        let path = f.path.clone();
        before_swap_for_tests(Some(Box::new(move |_| {
            editor_saves(&path, "settings.json", b"saved by the editor");
        })));
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| create_if_absent(&e, b"new", &|_, _| Ok(()), m)).unwrap();
        assert_eq!(done, Published::Changed);
        assert_eq!(f.read("settings.json"), b"saved by the editor");
        assert_eq!(f.names(), ["other", "settings.json"]);
    }

    #[test]
    fn create_publishes_a_private_file_where_none_stands() {
        use std::os::unix::fs::PermissionsExt;
        let f = Folder::with("other", b"x");
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| create_if_absent(&e, b"new", &|_, _| Ok(()), m)).unwrap();
        assert_eq!(done, Published::Done);
        assert_eq!(f.read("settings.json"), b"new");
        let mode = fs::metadata(f.path.join("settings.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(f.names(), ["other", "settings.json"]);
    }

    #[test]
    fn remove_deletes_an_unchanged_file() {
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| remove_if_unchanged(&e, &old, m)).unwrap();
        assert_eq!(done, Published::Done);
        assert!(f.names().is_empty(), "{:?}", f.names());
    }

    /// The ISSUE-2164 loss on a removal: a save that lands after the last check is not deleted.
    #[test]
    fn remove_keeps_a_save_that_lands_after_the_last_check() {
        let _hooks = Hooks;
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        let path = f.path.clone();
        before_swap_for_tests(Some(Box::new(move |_| {
            editor_saves(&path, "settings.json", b"saved by the editor");
        })));
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| remove_if_unchanged(&e, &old, m)).unwrap();
        assert_eq!(done, Published::Changed);
        assert_eq!(f.read("settings.json"), b"saved by the editor");
        assert_eq!(f.names(), ["settings.json"]);
    }

    /// A save that lands while the file is set aside stands, and the file that was read is
    /// removed.
    #[test]
    fn remove_leaves_a_save_that_lands_while_the_file_is_aside() {
        let _hooks = Hooks;
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        let path = f.path.clone();
        let mut fired = false;
        on_durable(Some(Box::new(move |step, at| {
            if matches!(step, DurableStep::Rename { .. }) && at == Boundary::After && !fired {
                fired = true;
                editor_saves(&path, "settings.json", b"saved by the editor");
            }
            Ok(())
        })));
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| remove_if_unchanged(&e, &old, m)).unwrap();
        assert_eq!(done, Published::Done);
        assert_eq!(f.read("settings.json"), b"saved by the editor");
        assert_eq!(f.names(), ["settings.json"]);
    }

    /// A file that changed in place while it was aside is put back; when a newer save stands
    /// already, that save stays and the changed file stays aside, never removed.
    #[test]
    fn remove_never_deletes_a_file_it_did_not_verify() {
        let _hooks = Hooks;
        let f = Folder::with("settings.json", b"old");
        let old = seen(&f, "settings.json");
        let path = f.path.clone();
        let mut fired = false;
        on_durable(Some(Box::new(move |step, at| {
            if matches!(step, DurableStep::Rename { .. }) && at == Boundary::After && !fired {
                fired = true;
                fs::write(path.join(".settings.json.tmp"), b"edited in place").unwrap();
                editor_saves(&path, "settings.json", b"saved by the editor");
            }
            Ok(())
        })));
        let e = f.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| remove_if_unchanged(&e, &old, m)).unwrap();
        assert_eq!(done, Published::Changed);
        assert_eq!(f.read("settings.json"), b"saved by the editor");
        assert_eq!(f.read(".settings.json.tmp"), b"edited in place");

        // without a newer save, the changed file goes back where it was
        let g = Folder::with("settings.json", b"old");
        let old = seen(&g, "settings.json");
        fs::write(g.path.join("settings.json"), b"edited in place").unwrap();
        let e = g.entry("settings.json", ".settings.json.tmp");
        let done = quiet(|m| remove_if_unchanged(&e, &old, m)).unwrap();
        assert_eq!(done, Published::Changed);
        assert_eq!(g.read("settings.json"), b"edited in place");
        assert_eq!(g.names(), ["settings.json"]);
    }

    #[test]
    fn setup_replace_keeps_the_name_and_the_mode_of_the_file_it_wrote() {
        use std::os::unix::fs::PermissionsExt;
        let f = Folder::with("AGENTS.md", b"mine\n");
        fs::set_permissions(f.path.join("AGENTS.md"), fs::Permissions::from_mode(0o640)).unwrap();
        let old = Seen::read_path(&f.path.join("AGENTS.md"), u64::MAX).unwrap();
        let path = f.path.join("AGENTS.md");
        let done = replace_path_if_unchanged(&path, &old, b"stub\nmine\n", Some(old.permissions()))
            .unwrap();
        assert_eq!(done, Published::Done);
        assert_eq!(f.read("AGENTS.md"), b"stub\nmine\n");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert_eq!(f.names(), ["AGENTS.md"]);

        // a save that lands at the last moment keeps its own mode and bytes
        let _hooks = Hooks;
        let old = Seen::read_path(&path, u64::MAX).unwrap();
        let dir = f.path.clone();
        before_swap_for_tests(Some(Box::new(move |_| {
            editor_saves(&dir, "AGENTS.md", b"saved by the editor");
        })));
        let done = replace_path_if_unchanged(&path, &old, b"stub\nmine\n", Some(old.permissions()))
            .unwrap();
        assert_eq!(done, Published::Changed);
        assert_eq!(f.read("AGENTS.md"), b"saved by the editor");
        assert_ne!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(f.names(), ["AGENTS.md"]);
    }

    #[test]
    fn setup_create_never_replaces_a_file_that_appeared() {
        let _hooks = Hooks;
        let f = Folder::with("other", b"x");
        let path = f.path.join("AGENTS.md");
        let dir = f.path.clone();
        before_swap_for_tests(Some(Box::new(move |_| {
            editor_saves(&dir, "AGENTS.md", b"saved by the editor");
        })));
        assert_eq!(
            create_path_if_absent(&path, b"stub\n").unwrap(),
            Published::Changed
        );
        assert_eq!(f.read("AGENTS.md"), b"saved by the editor");
        before_swap_for_tests(None);
        fs::remove_file(&path).unwrap();
        assert_eq!(
            create_path_if_absent(&path, b"stub\n").unwrap(),
            Published::Done
        );
        assert_eq!(f.read("AGENTS.md"), b"stub\n");
        assert_eq!(f.names(), ["AGENTS.md", "other"]);
    }
}
