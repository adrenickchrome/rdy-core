//! The Unix side of [`crate::platform`] (FW-XP1 D-1RXEA).
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// A directory short enough for a socket path under it: `$RDY_QA_SHORT_TMP` when it is set
/// (the gate's `--tmp-root`), else `/tmp` (macOS `sun_path` is 104 bytes and its `temp_dir()` is
/// already about 50).
pub fn short_tmp_root() -> &'static Path {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| super::short_tmp_override().unwrap_or_else(|| PathBuf::from("/tmp")))
}

/// The anonymous resident memory of process `pid` in bytes: the `RssAnon:` line of
/// `/proc/<pid>/status`. Linux only: `None` on other Unix systems, and when the file or the line
/// cannot be read.
pub fn rss_anon_bytes(pid: u32) -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    crate::soak::parse_rss_anon(&text)
}

/// Whether process `pid` has exited: `ps` lists no such process, or lists a zombie (killed, not
/// yet reaped by its parent).
pub fn process_exited(pid: u32) -> bool {
    match Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) => {
            let stat = String::from_utf8_lossy(&o.stdout);
            let stat = stat.trim();
            !o.status.success() || stat.is_empty() || stat.starts_with('Z')
        }
        Err(e) => panic!("cannot run ps: {e}"),
    }
}

/// Whether process `pid` is alive (`kill -0` succeeds).
pub fn process_running(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// SIGKILLs process `pid` (`kill -9`); panics if the command cannot run or fails.
pub fn kill_hard(pid: u32) {
    let status = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -9 {pid} failed");
}

/// Puts the child `cmd` starts in its own process group.
pub fn own_process_group(cmd: &mut Command) {
    cmd.process_group(0);
}

/// The processes a test owns, to end together. Here each member leads a process group of its own
/// (a daemon's `setsid` leaves that group, so a daemon is ended by its own stop, as before); on
/// Windows the group is one Job Object, which also holds every descendant. Dropping it ends
/// nothing on Unix and everything on Windows: a test that needs a process to outlive its owner
/// does not hold it here.
#[derive(Debug, Default)]
pub struct ProcessGroup {
    leaders: Mutex<Vec<u32>>,
}

impl ProcessGroup {
    pub fn new() -> io::Result<Self> {
        Ok(Self::default())
    }

    /// Starts `cmd` as a member of this group, in a process group of its own.
    pub fn spawn(&self, cmd: &mut Command) -> io::Result<Child> {
        own_process_group(cmd);
        let child = cmd.spawn()?;
        self.leaders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(child.id());
        Ok(child)
    }

    /// `Command::output` for a member: stdin null, stdout and stderr captured. Its group is
    /// forgotten once it is reaped, so no stale id is ever signalled.
    pub fn output(&self, cmd: &mut Command) -> io::Result<Output> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = self.spawn(cmd)?;
        let pid = child.id();
        let out = child.wait_with_output();
        self.leaders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|p| *p != pid);
        out
    }

    /// Ends every member that still runs. A group with nothing left is already stopped, which
    /// is success. The first failure is returned after every group was tried.
    pub fn kill(&self) -> io::Result<()> {
        let leaders = self
            .leaders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut first = Ok(());
        for pid in leaders {
            if let Err(e) = kill_process_group(pid) {
                first = first.and(Err(e));
            }
        }
        first
    }

    /// Asks every member that still runs to stop (SIGTERM to its process group), waits up to
    /// `grace` for the groups to empty, then ends what is left ([`Self::kill`], SIGKILL). Only
    /// the groups this value started are signalled.
    pub fn stop(&self, grace: Duration) -> io::Result<()> {
        let leaders = self
            .leaders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        for pid in &leaders {
            // a group that is already empty refuses the signal, which is fine
            let _ = signal_group(*pid, "TERM");
        }
        let until = Instant::now() + grace;
        while Instant::now() < until
            && leaders
                .iter()
                .any(|pid| signal_group(*pid, "0").is_ok_and(|alive| alive))
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        self.kill()
    }
}

/// Sends `sig` (a `kill -s` name, or `0` to probe) to the process group `pid` leads; whether a
/// member received it. PID 0 and a PID outside the signed range are refused.
fn signal_group(pid: u32, sig: &str) -> io::Result<bool> {
    if pid == 0 || i32::try_from(pid).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{pid} is not a process group this process started"),
        ));
    }
    Ok(Command::new("kill")
        .args(["-s", sig, "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?
        .success())
}

/// Where [`tcp_listen_ports`] reads: `proc` (the kernel's tables), or `lsof` where the host has
/// no tables a test can read (macOS, a developer host only).
#[cfg(target_os = "linux")]
pub const LISTENER_CENSUS: &str = "proc";
#[cfg(not(target_os = "linux"))]
pub const LISTENER_CENSUS: &str = "lsof";

/// Opens `path` for append, creating it with mode 0o600.
pub fn open_private_log(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}

/// Makes `link` a symbolic link to `target`.
pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Makes `link` a second name for the existing directory `target`: a symbolic link here. The
/// other platform's counterpart needs no privilege.
pub fn dir_alias(target: &Path, link: &Path) -> io::Result<()> {
    symlink(target, link)
}

/// Whether the system refuses this account to follow a link on the way to `path`. It never does
/// here: a link a user made is followed.
pub fn follow_refused(path: &Path) -> bool {
    let _ = path;
    false
}

/// Removes the link `link` that [`dir_alias`] or [`symlink`] made to a directory, as an entry; its
/// target is never entered.
pub fn remove_dir_link(link: &Path) -> io::Result<()> {
    std::fs::remove_file(link)
}

/// Makes `new` a link with the target of the link `link`, as written there.
pub fn copy_link(link: &Path, new: &Path) -> io::Result<()> {
    symlink(&std::fs::read_link(link)?, new)
}

/// Sets the permission bits of `path` to `mode` (for example `0o555` for a read-only directory).
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// The permission bits of `path` (`mode & 0o7777`), following a symlink.
pub fn mode_of(path: &Path) -> io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(std::fs::metadata(path)?.permissions().mode() & 0o7777)
}

/// Makes the file `path` readable by every account (mode 0o644): a file that is no longer
/// private.
pub fn open_to_everyone(path: &Path) -> io::Result<()> {
    set_mode(path, 0o644)
}

/// What [`another_account_can_read`] proves on this platform. Unix has no second-account
/// fixture, so it reads only the mode and the owner of the opened handle: no process of another
/// account tries the read.
pub const ANOTHER_ACCOUNT_PROOF: &str =
    "the mode and the owner of the opened handle (this platform has no second-account fixture)";

/// Unix has no second-account fixture to miss: [`another_account_can_read`] needs no other
/// account, so no run leaves the check out.
pub fn hosted_without_second_account() -> bool {
    false
}

/// Lets another account read and list the directory `dir` (mode 0o755): the control that shows
/// [`another_account_can_read`] can say yes.
pub fn share_with_another_account(dir: &Path) -> io::Result<()> {
    set_mode(dir, 0o755)
}

/// Whether an account other than this one may read `path`, judged from the handle that opens it
/// without following a link: a read bit for its group or for others, or an owner that is not
/// this account (an owner can change the mode). See [`ANOTHER_ACCOUNT_PROOF`].
pub fn another_account_can_read(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let f = rdy_store::pio::open_no_follow(OpenOptions::new().read(true), path)?;
    let meta = f.metadata()?;
    Ok(meta.mode() & 0o044 != 0 || meta.uid() != rdy_store::pio::own_uid())
}

/// A directory that no normal user can write in while this value lives (FW-XP1 Phase 4, the
/// filesystem fixtures). Unix: the mode drops to 0o555, and the old mode returns when the value
/// is dropped. Root ignores modes, so a test that expects a refused write skips that part for
/// it. Only the directory itself changes, never what it holds.
pub struct ReadOnlyDir {
    path: PathBuf,
    mode: u32,
}

impl ReadOnlyDir {
    /// Makes `path` read-only. The change is read back before this returns, so the test that
    /// calls it knows the setup took hold.
    pub fn new(path: &Path) -> io::Result<ReadOnlyDir> {
        let mode = mode_of(path)?;
        set_mode(path, 0o555)?;
        let dir = ReadOnlyDir {
            path: path.to_path_buf(),
            mode,
        };
        if mode_of(path)? != 0o555 {
            return Err(io::Error::other("the directory is still writable"));
        }
        Ok(dir)
    }
}

impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        let _ = set_mode(&self.path, self.mode);
    }
}

/// The bytes of a file that a live store may hold, as a kill of its process would leave them.
pub fn read_live_file(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path)
}

/// Makes `new` a second name of the file `existing`.
pub fn hard_link(existing: &Path, new: &Path) -> io::Result<()> {
    std::fs::hard_link(existing, new)
}

/// How many names the file `path` has, read from an open handle.
pub fn link_count(path: &Path) -> io::Result<u64> {
    rdy_store::fileid::links_of(&File::open(path)?, path)
}

/// The directory that holds `path` and `path`'s own entry name in it.
fn entry_of(path: &Path) -> io::Result<(&Path, &std::ffi::OsStr)> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok((parent, name)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} names no directory entry", path.display()),
        )),
    }
}

/// Opens the directory `path` for the `*_at` calls below; links in `path` are followed (the
/// caller trusts this path). Anything that is not a directory is refused.
pub fn open_dir(path: &Path) -> io::Result<File> {
    rdy_store::pio::open_dir(path)
}

/// Creates the new directory `name` in the open directory `parent`, private to this user
/// whatever the umask, and returns a handle to it. mkdir makes it with mode 0o700, which a
/// umask can only narrow; it is then set to exactly 0o700 through a handle that never follows
/// a link, and checked to be a directory this user owns. An existing `name` is
/// `ErrorKind::AlreadyExists`. If a step after mkdir fails, the directory is removed again
/// while it is still empty: by name when it could not be opened (rmdir refuses a link and a
/// directory that is not empty), else only while `name` still holds the directory this user
/// made.
pub fn create_private_dir_at(parent: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    create_private_dir_with(parent, name, &open_made_dir)
}

/// How [`create_private_dir_at`] opens the directory it just made; tests make it fail.
type OpenMadeDir = dyn Fn(&File, &std::ffi::OsStr) -> io::Result<File>;

/// Opens the directory `name` that mkdir just made in `parent`, never through a link.
fn open_made_dir(parent: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    use rdy_store::pio;
    match pio::open_dir_at(parent, name) {
        // a umask that took the owner's bits: give them back, then open
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            pio::set_mode_at(parent, name, 0o700).and_then(|()| pio::open_dir_at(parent, name))
        }
        opened => opened,
    }
}

/// [`create_private_dir_at`], opening the new directory with `open`.
fn create_private_dir_with(
    parent: &File,
    name: &std::ffi::OsStr,
    open: &OpenMadeDir,
) -> io::Result<File> {
    use rdy_store::pio;
    pio::create_private_dir_at(parent, name)?;
    let dir = match open(parent, name) {
        Ok(dir) => dir,
        Err(e) => {
            // no handle yet: rmdir by name removes only an empty directory, never a link
            let _ = pio::remove_dir_at(parent, name);
            return Err(e);
        }
    };
    let checked = (|| {
        dir.set_permissions(pio::permissions(0o700))?;
        let meta = dir.metadata()?;
        if meta.is_dir() && pio::owner(&meta) == pio::own_uid() && pio::is_private_dir(&meta) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "not a private directory of this user",
            ))
        }
    })();
    match checked {
        Ok(()) => Ok(dir),
        Err(e) => {
            let ours = dir
                .metadata()
                .is_ok_and(|m| pio::owner(&m) == pio::own_uid());
            if ours && holds_file(parent, name, &dir).unwrap_or(false) {
                let _ = pio::remove_dir_at(parent, name);
            }
            Err(e)
        }
    }
}

/// Opens the file `path` for reading, never through a link at its last entry (the directories
/// above it are trusted) and without waiting on a FIFO. A link there is
/// `ErrorKind::InvalidInput`, and so is a file that is not regular and cannot be opened (a
/// socket, a FIFO or device without access): which kind of failure the open had depends on
/// the kind of file. The caller judges the file's kind and size from the handle and reads that
/// same handle, so a path changed after the open changes nothing.
pub fn open_input(path: &Path) -> io::Result<File> {
    let (parent, name) = entry_of(path)?;
    let dir = rdy_store::pio::open_dir(parent)?;
    rdy_store::pio::open_read_at(&dir, name).map_err(|e| {
        if rdy_store::pio::is_link_refusal(&e) {
            return io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a symbolic link", path.display()),
            );
        }
        // the open failed, so only the error is at stake: the entry's own type, unfollowed
        match std::fs::symlink_metadata(path) {
            Ok(meta) if !meta.file_type().is_file() => io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ),
            _ => e,
        }
    })
}

/// Creates the new file `name` in the open directory `dir`, for reading and writing, never
/// through a link: anything already at `name` is `ErrorKind::AlreadyExists`. Its mode is 0o600
/// less the umask until [`set_file_mode`] sets it.
pub fn create_new_at(dir: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    rdy_store::pio::create_private_at(dir, name)
}

/// Whether the entry `name` in the open directory `dir` is still the file or directory `file`
/// (the same device and inode). A missing entry, or a link in its place, is not.
pub fn holds_file(dir: &File, name: &std::ffi::OsStr, file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    match rdy_store::pio::open_read_at(dir, name) {
        Ok(found) => {
            let (a, b) = (found.metadata()?, file.metadata()?);
            Ok(a.dev() == b.dev() && a.ino() == b.ino())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound || rdy_store::pio::is_link_refusal(&e) => {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Whether `path`, its links followed, opens the open directory `dir` now (the same device and
/// inode). A path that cannot be opened as a directory does not.
pub fn opens_dir(path: &Path, dir: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (open_dir(path).and_then(|d| d.metadata()), dir.metadata()) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Whether the open directory `dir` holds no entry (`.` and `..` aside). It is listed in this
/// process through the handle, never through a path, and starts no process.
pub fn is_empty_dir(dir: &File) -> io::Result<bool> {
    rdy_store::pio::is_empty_dir(dir)
}

/// Removes the entry `name` (not a directory) from the open directory `dir`; a link is removed,
/// never followed.
pub fn remove_file_at(dir: &File, name: &std::ffi::OsStr) -> io::Result<()> {
    rdy_store::pio::remove_file_at(dir, name)
}

/// Removes the empty directory `name` from the open directory `dir`; a link is never followed.
pub fn remove_dir_at(dir: &File, name: &std::ffi::OsStr) -> io::Result<()> {
    rdy_store::pio::remove_dir_at(dir, name)
}

/// Renames the entry `from` to `to`, both in the open directory `dir`.
pub fn rename_at(dir: &File, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> io::Result<()> {
    rdy_store::pio::rename_at(dir, from, to)
}

pub use rdy_store::pio::{ProgramInDir, StartPin};

/// Makes the child that `cmd` spawns start in the open directory `dir`, whatever later happens
/// to the paths that led to it. The caller holds the returned guard until the child is waited.
pub fn start_in_dir(cmd: &mut Command, dir: &File) -> io::Result<StartPin> {
    rdy_store::pio::start_in_dir(cmd, dir)
}

/// The path of the program `name` in the open directory `dir`, for a child that
/// [`start_in_dir`] starts there; the caller holds it until the child is waited.
pub fn program_in_dir(dir: &File, name: &std::ffi::OsStr) -> io::Result<ProgramInDir> {
    rdy_store::pio::program_in_dir(dir, name)
}

/// Sets the permission bits of the open file `file` to `mode`.
pub fn set_file_mode(file: &File, mode: u32) -> io::Result<()> {
    file.set_permissions(rdy_store::pio::permissions(mode))
}

/// The output cap of a release tool's child process (the version probe, tar, `uname`).
pub const RELEASE_CHILD_OUTPUT_MAX: usize = 1_048_576;
/// The hang guard of a release tool's child process, never a measure: tar of an archive at
/// the binary cap (over 512 MiB) can take more than 30 s on a loaded machine.
pub const RELEASE_CHILD_DEADLINE: Duration = Duration::from_secs(300);

/// SIGKILLs every process in the group `pid` leads: a group that [`own_process_group`] made.
/// A group with no member left is already stopped, which is success. PID 0 (the caller's own
/// group) and a PID outside the signed range are refused.
pub fn kill_process_group(pid: u32) -> io::Result<()> {
    if pid == 0 || i32::try_from(pid).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{pid} is not a process group this process started"),
        ));
    }
    let group = format!("-{pid}");
    let signal = |sig: &str| {
        Command::new("kill")
            .args(["-s", sig, "--", &group])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    };
    if signal("KILL")?.success() || !signal("0")?.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "process group {pid} is still running and could not be killed"
    )))
}

/// What the bounded runner's workers report to it.
enum RunEvent {
    /// The output passed the cap.
    Overflow,
    /// A pipe could not be read.
    PipeError(io::Error),
    /// A drain reached the end of its pipe (or stopped).
    DrainDone,
    /// The direct child ended (or could not be waited on).
    Exited(io::Result<ExitStatus>),
    /// The deadline passed: the runner's own timeout, or a test's [`Expiry`].
    Expired,
    /// A test's [`WatchExpiry::expire_once_exited`]: the expiry, once the direct child is reaped.
    ExpireOnExit,
}

/// Ends a bounded run as its deadline would: the runner's internal wait path, for tests.
pub(crate) struct Expiry(mpsc::Sender<RunEvent>);

impl Expiry {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn expire(self) {
        let _ = self.0.send(RunEvent::Expired);
    }
}

/// One bounded run: its result and what its tests check about the cleanup.
pub(crate) struct BoundedRun {
    pub(crate) result: io::Result<Output>,
    /// The bytes kept from both streams together (at most the cap).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) retained: usize,
    /// The drain workers joined: 2 once both streams were read to the end or stopped.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) drains_joined: usize,
    /// The direct child's PID, which is also its process group's ID, once it started.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) pid: Option<u32>,
}

/// Runs `command` in a process group of its own, with stdin from `stdin` (null when `None`)
/// and stdout and stderr captured under one combined cap of `max_output` bytes.
///
/// When the direct child exits, the group is stopped, so a descendant in the group that still
/// holds a stream cannot keep a drain running. On overflow, at `deadline`, on a read error or a
/// setup failure, the group is stopped too; the runner then waits for the direct child, cancels
/// both drains and joins them. A drain's read waits at most [`DRAIN_TICK`] before it checks for
/// cancellation, so a process that left the group and keeps the streams open cannot hold the
/// runner past its deadline. Overflow is `InvalidData`, the deadline `TimedOut`, and a setup,
/// read or cleanup failure keeps its own kind. A cleanup failure is the result even after an
/// earlier failure, and never becomes success. A nonzero exit status is an `Output`, for the
/// caller to judge.
///
/// The streams are Unix socket pairs rather than pipes: std gives a socket a read timeout,
/// which is what makes a drain cancellable.
pub fn run_bounded(
    command: Command,
    stdin: Option<File>,
    max_output: usize,
    deadline: Duration,
) -> io::Result<Output> {
    let until = Instant::now().checked_add(deadline);
    run_bounded_inner(command, stdin, None, max_output, until, drop).result
}

/// [`run_bounded`] with the child's stdout written to the open file `stdout` instead of
/// captured: only stderr counts against `max_output`, and the `Output`'s stdout is empty. The
/// child writes through the handle, never through a path.
pub fn run_bounded_to(
    command: Command,
    stdin: Option<File>,
    stdout: File,
    max_output: usize,
    deadline: Duration,
) -> io::Result<Output> {
    let until = Instant::now().checked_add(deadline);
    run_bounded_inner(command, stdin, Some(stdout), max_output, until, drop).result
}

#[cfg(test)]
thread_local! {
    /// How many processes the bounded runner has started on this thread (a test hook).
    static RUNNER_STARTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many processes the bounded runner has started on this thread so far: tests use it to
/// see every process a check starts, not only those a hook is told of.
#[cfg(test)]
pub(crate) fn runner_starts() -> usize {
    RUNNER_STARTS.with(std::cell::Cell::get)
}

/// How long a drain's read waits before it checks whether the run cancelled it.
const DRAIN_TICK: Duration = Duration::from_millis(20);

/// One captured stream: the runner's end, and the child's end for `Stdio`.
fn stream_pair() -> io::Result<(UnixStream, Stdio)> {
    let (ours, theirs) = UnixStream::pair()?;
    ours.set_read_timeout(Some(DRAIN_TICK))?;
    Ok((ours, Stdio::from(std::os::fd::OwnedFd::from(theirs))))
}

/// [`run_bounded`] with stdout to a file when `stdout` is given (as [`run_bounded_to`]), an
/// absolute deadline (`None`: none) and `on_start`, which receives the run's [`Expiry`] once
/// the child and its workers started.
pub(crate) fn run_bounded_inner(
    mut command: Command,
    stdin: Option<File>,
    stdout: Option<File>,
    max_output: usize,
    deadline: Option<Instant>,
    on_start: impl FnOnce(Expiry),
) -> BoundedRun {
    let not_started = |e| BoundedRun {
        result: Err(e),
        retained: 0,
        drains_joined: 0,
        pid: None,
    };
    let captured_out = match stdout {
        Some(file) => Ok((None, Stdio::from(file))),
        None => stream_pair().map(|(ours, theirs)| (Some(ours), theirs)),
    };
    let (out, err) = match (captured_out, stream_pair()) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(e), _) | (_, Err(e)) => return not_started(e),
    };
    own_process_group(&mut command);
    command
        .stdin(stdin.map_or_else(Stdio::null, Stdio::from))
        .stdout(out.1)
        .stderr(err.1);
    #[cfg(test)]
    RUNNER_STARTS.with(|n| n.set(n.get() + 1));
    let spawned = command.spawn();
    // the command holds the child's ends: drop them, or no drain would see the end of a stream
    drop(command);
    let child = match spawned {
        Ok(child) => child,
        Err(e) => return not_started(e),
    };
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    let count = Arc::new(AtomicUsize::new(0));
    let cancel = Arc::new(AtomicBool::new(false));
    let mut failure: Option<io::Error> = None;
    // one drain per captured stream; a stdout that goes to a file has none
    let mut drains: [Option<std::thread::JoinHandle<Vec<u8>>>; 2] = [None, None];
    for (slot, stream) in drains.iter_mut().zip([out.0, Some(err.0)]) {
        let Some(stream) = stream else { continue };
        match spawn_drain(stream, &count, &cancel, max_output, &tx) {
            Ok(handle) => *slot = Some(handle),
            Err(e) => failure = failure.or(Some(e)),
        }
    }
    let running = drains.iter().flatten().count();
    let child = Arc::new(Mutex::new(child));
    let waiter = {
        let (child, tx) = (child.clone(), tx.clone());
        std::thread::Builder::new()
            .name("rdy-qa-wait".into())
            .spawn(move || {
                let status = match child.lock() {
                    Ok(mut c) => c.wait(),
                    Err(_) => Err(io::Error::other("the child's lock is poisoned")),
                };
                let _ = tx.send(RunEvent::Exited(status));
            })
    };
    let waiter = match waiter {
        Ok(handle) => Some(handle),
        Err(e) => {
            failure = failure.or(Some(e));
            None
        }
    };
    on_start(Expiry(tx.clone()));
    drop(tx);

    let mut status: Option<ExitStatus> = None;
    let mut exited = false;
    let mut drains_done = 0;
    if failure.is_none() {
        failure = loop {
            let event = match deadline {
                Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(event) => event,
                    Err(mpsc::RecvTimeoutError::Timeout) => RunEvent::Expired,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break Some(lost()),
                },
                None => match rx.recv() {
                    Ok(event) => event,
                    Err(_) => break Some(lost()),
                },
            };
            match event {
                RunEvent::Overflow => {
                    break Some(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("the child's output passed {max_output} bytes"),
                    ));
                }
                RunEvent::PipeError(e) => break Some(e),
                RunEvent::Expired => {
                    break Some(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the child passed its deadline",
                    ));
                }
                RunEvent::Exited(result) => {
                    exited = true;
                    match result {
                        // a descendant may still hold a stream: stop the whole group
                        Ok(s) => match kill_process_group(pid) {
                            Ok(()) => status = Some(s),
                            Err(e) => break Some(e),
                        },
                        Err(e) => break Some(e),
                    }
                }
                RunEvent::DrainDone => drains_done += 1,
                RunEvent::ExpireOnExit => {}
            }
            if status.is_some() && drains_done == running {
                break None;
            }
        };
    }

    // Cleanup: stop the group, reap the direct child, then cancel and join the drains, whose
    // reads end within a tick whoever still holds the streams.
    let mut cleanup: Option<io::Error> = None;
    if failure.is_some() {
        if let Err(e) = kill_process_group(pid) {
            cleanup = Some(e);
        }
        if !exited {
            let reaped =
                waiter.is_some() && rx.iter().any(|event| matches!(event, RunEvent::Exited(_)));
            if !reaped {
                match child.lock() {
                    Ok(mut c) => {
                        if let Err(e) = c.wait() {
                            cleanup = cleanup.or(Some(e));
                        }
                    }
                    Err(_) => cleanup = cleanup.or(Some(lost())),
                }
            }
        }
    }
    cancel.store(true, Ordering::SeqCst);
    if let Some(waiter) = waiter
        && waiter.join().is_err()
    {
        cleanup = cleanup.or(Some(lost()));
    }
    let mut drains_joined = 0;
    let [stdout, stderr] = drains.map(|drain| match drain.map(|d| d.join()) {
        Some(Ok(bytes)) => {
            drains_joined += 1;
            bytes
        }
        Some(Err(_)) => {
            cleanup = cleanup.take().or(Some(lost()));
            Vec::new()
        }
        None => Vec::new(),
    });
    let retained = stdout.len() + stderr.len();
    let result = settle(failure, cleanup, status, stdout, stderr);
    BoundedRun {
        result,
        retained,
        drains_joined,
        pid: Some(pid),
    }
}

/// The runner's own failure: a worker it waits on is gone.
fn lost() -> io::Error {
    io::Error::other("the bounded runner lost its workers")
}

/// A bounded run's result from what its run and its cleanup found: a cleanup failure first,
/// then the run's own failure, then the child's output.
fn settle(
    failure: Option<io::Error>,
    cleanup: Option<io::Error>,
    status: Option<ExitStatus>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
) -> io::Result<Output> {
    match (cleanup.or(failure), status) {
        (Some(e), _) => Err(e),
        (None, Some(status)) => Ok(Output {
            status,
            stdout,
            stderr,
        }),
        (None, None) => Err(lost()),
    }
}

/// Starts a drain of `stream`.
fn spawn_drain<R: Read + Send + 'static>(
    stream: R,
    count: &Arc<AtomicUsize>,
    cancel: &Arc<AtomicBool>,
    max_output: usize,
    tx: &mpsc::Sender<RunEvent>,
) -> io::Result<std::thread::JoinHandle<Vec<u8>>> {
    let (count, cancel, tx) = (count.clone(), cancel.clone(), tx.clone());
    std::thread::Builder::new()
        .name("rdy-qa-drain".into())
        .spawn(move || drain_bounded(stream, &count, &cancel, max_output, &tx))
}

/// Reads `stream` to its end, keeping each byte only while the count both streams share stays
/// within `max_output`; a byte is counted before it is kept. A read that times out only checks
/// `cancel`, which stops the drain. Reports overflow or a read error, then stops; always
/// reports that it is done.
fn drain_bounded(
    mut stream: impl Read,
    count: &AtomicUsize,
    cancel: &AtomicBool,
    max_output: usize,
    tx: &mpsc::Sender<RunEvent>,
) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buf = [0u8; 8192];
    while !cancel.load(Ordering::SeqCst) {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let before = count.fetch_add(n, Ordering::SeqCst);
                let room = max_output.saturating_sub(before).min(n);
                kept.extend_from_slice(&buf[..room]);
                if before.saturating_add(n) > max_output {
                    let _ = tx.send(RunEvent::Overflow);
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => {
                let _ = tx.send(RunEvent::PipeError(e));
                break;
            }
        }
    }
    let _ = tx.send(RunEvent::DrainDone);
    kept
}

/// The watchdog's bound on one watched command, the end of its output included. It only turns a
/// hang into a test failure: it is no speed check and no hook deadline.
pub const WATCHDOG_RUN: Duration = Duration::from_secs(600);
/// The watchdog's own bound on its cleanup after an expiry. A cleanup that does not finish within
/// it is a failure.
pub const WATCHDOG_CLEANUP: Duration = Duration::from_secs(60);
/// The most bytes a watched command's two streams keep together.
const WATCHED_OUTPUT: usize = 64 << 20;

/// Ends a watched run as its bound would: the watchdog's own event, which a test injects through
/// the run's start hook ([`ProcessGroup::watched`]). Nothing else in the run hears of it.
pub struct WatchExpiry(mpsc::Sender<RunEvent>);

impl WatchExpiry {
    pub fn expire(self) {
        let _ = self.0.send(RunEvent::Expired);
    }

    /// The expiry, as soon as the direct child has exited and been reaped: for a test of a
    /// descendant that outlives its parent.
    pub fn expire_once_exited(self) {
        let _ = self.0.send(RunEvent::ExpireOnExit);
    }
}

/// What a watched run did, for its tests.
#[doc(hidden)]
pub struct WatchedRun {
    /// The output, or the failure that names the test, the command, the processes it ended and
    /// what the streams held so far.
    pub result: Result<Output, String>,
    /// The direct child, once it started.
    pub pid: Option<u32>,
    /// Whether the direct child was waited for.
    pub reaped: bool,
    /// The stream readers joined: 2 once both were.
    pub drains_joined: usize,
    /// Every process the expiry's cleanup ended.
    pub ended: Vec<u32>,
}

/// The full libtest name of the running test: libtest names each test's thread so.
fn test_name() -> String {
    std::thread::current()
        .name()
        .unwrap_or("an unnamed thread")
        .to_string()
}

/// A watched run's failure text.
fn watch_failure(
    what: &str,
    command: &str,
    pid: u32,
    ended: &[u32],
    out: &[u8],
    err: &[u8],
) -> String {
    format!(
        "watchdog: {} {what}: command {command}, process {pid}, tree {ended:?}\nstdout so far:\n{}\nstderr so far:\n{}",
        test_name(),
        String::from_utf8_lossy(out),
        String::from_utf8_lossy(err),
    )
}

impl ProcessGroup {
    /// [`ProcessGroup::output`] under the watchdog: stdin from `stdin` (null when `None`), stdout
    /// and stderr captured. The command, the end of its output included, has [`WATCHDOG_RUN`];
    /// past it the run fails and its whole tree ends ([`ProcessGroup::watched`]). A run that ends
    /// on its own leaves alone a daemon it started: it outlives the command.
    pub fn output_watched(
        &self,
        cmd: &mut Command,
        stdin: Option<&[u8]>,
        roots: &[PathBuf],
    ) -> Result<Output, String> {
        self.watched(cmd, stdin, roots, |_| {}).result
    }

    /// [`ProcessGroup::output_watched`] with `on_start`, which receives the run's
    /// [`WatchExpiry`] once the child and its readers started. At the expiry the run stops the
    /// child's tree: every process of its process group and every descendant, found again until
    /// none is left, and every daemon of a project under `roots`, known by that exact project
    /// path and the pid its run directory records. It freezes them, kills them, reaps the child
    /// and joins the readers, all within [`WATCHDOG_CLEANUP`]. The result is always a failure.
    #[doc(hidden)]
    pub fn watched(
        &self,
        cmd: &mut Command,
        stdin: Option<&[u8]>,
        roots: &[PathBuf],
        on_start: impl FnOnce(WatchExpiry),
    ) -> WatchedRun {
        let command = format!("{cmd:?}");
        let not_started = |e: String| WatchedRun {
            result: Err(format!(
                "watchdog: {}: {command} did not start: {e}",
                test_name()
            )),
            pid: None,
            reaped: false,
            drains_joined: 0,
            ended: vec![],
        };
        let (out, err) = match (stream_pair(), stream_pair()) {
            (Ok(out), Ok(err)) => (out, err),
            (Err(e), _) | (_, Err(e)) => return not_started(e.to_string()),
        };
        let input = match stdin {
            Some(bytes) => match std::io::pipe() {
                Ok((r, w)) => Some((Stdio::from(r), w, bytes.to_vec())),
                Err(e) => return not_started(e.to_string()),
            },
            None => None,
        };
        let (input_stdio, writer) = match input {
            Some((r, w, bytes)) => (r, Some((w, bytes))),
            None => (Stdio::null(), None),
        };
        cmd.stdin(input_stdio).stdout(out.1).stderr(err.1);
        let spawned = self.spawn(cmd);
        // the command holds the child's ends: replace them, or no reader would see the end
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = match spawned {
            Ok(child) => child,
            Err(e) => return not_started(e.to_string()),
        };
        let pid = child.id();
        // the child's identity, while it cannot have been reaped: a reused pid is never ours
        let root = Root {
            pid,
            start: start_of(pid),
        };
        let writer = writer.map(|(mut w, bytes)| {
            std::thread::spawn(move || {
                use std::io::Write;
                // a child that ends first ends the write with an error: its own answer decides
                let _ = w.write_all(&bytes);
            })
        });
        let (tx, rx) = mpsc::channel();
        let count = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut failure: Option<String> = None;
        let mut drains: [Option<std::thread::JoinHandle<Vec<u8>>>; 2] = [None, None];
        for (slot, stream) in drains.iter_mut().zip([out.0, err.0]) {
            match spawn_drain(stream, &count, &cancel, WATCHED_OUTPUT, &tx) {
                Ok(handle) => *slot = Some(handle),
                Err(e) => failure = failure.or(Some(format!("a reader did not start: {e}"))),
            }
        }
        let running = drains.iter().flatten().count();
        let child = Arc::new(Mutex::new(child));
        let waiter = {
            let (child, tx) = (child.clone(), tx.clone());
            std::thread::Builder::new()
                .name("rdy-qa-watch".into())
                .spawn(move || {
                    let status = match child.lock() {
                        Ok(mut c) => c.wait(),
                        Err(_) => Err(io::Error::other("the child's lock is poisoned")),
                    };
                    let _ = tx.send(RunEvent::Exited(status));
                })
        };
        let waiter = match waiter {
            Ok(handle) => Some(handle),
            Err(e) => {
                failure = failure.or(Some(format!("the waiter did not start: {e}")));
                None
            }
        };
        on_start(WatchExpiry(tx.clone()));
        drop(tx);

        let until = Instant::now() + WATCHDOG_RUN;
        let mut status: Option<ExitStatus> = None;
        let mut exited = false;
        let mut drains_done = 0;
        let mut expire_on_exit = false;
        if failure.is_none() {
            failure = loop {
                let event = match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                    Ok(event) => event,
                    Err(mpsc::RecvTimeoutError::Timeout) => RunEvent::Expired,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break Some(lost().to_string()),
                };
                match event {
                    RunEvent::Overflow => {
                        break Some(format!("its output passed {WATCHED_OUTPUT} bytes"));
                    }
                    RunEvent::PipeError(e) => break Some(format!("a stream failed: {e}")),
                    RunEvent::Expired => {
                        break Some(format!(
                            "passed the watchdog's {} s",
                            WATCHDOG_RUN.as_secs()
                        ));
                    }
                    RunEvent::Exited(Ok(s)) => {
                        exited = true;
                        status = Some(s);
                    }
                    RunEvent::ExpireOnExit => expire_on_exit = true,
                    RunEvent::Exited(Err(e)) => {
                        exited = true;
                        break Some(format!("the wait failed: {e}"));
                    }
                    RunEvent::DrainDone => drains_done += 1,
                }
                if expire_on_exit && exited {
                    break Some(format!(
                        "passed the watchdog's {} s",
                        WATCHDOG_RUN.as_secs()
                    ));
                }
                if status.is_some() && drains_done == running {
                    break None;
                }
            };
        }

        // Cleanup of a failed run: end the whole tree, reap the child, stop and join the readers,
        // all within the cleanup bound.
        let mut ended = vec![];
        let mut cleanup: Option<String> = None;
        let mut reaped = exited;
        if failure.is_some() {
            let cleanup_until = Instant::now() + WATCHDOG_CLEANUP;
            match end_tree(&root, roots, cleanup_until) {
                Ok(all) => ended = all,
                Err(e) => cleanup = Some(e),
            }
            if !exited && waiter.is_some() {
                loop {
                    match rx.recv_timeout(cleanup_until.saturating_duration_since(Instant::now())) {
                        Ok(RunEvent::Exited(_)) => {
                            reaped = true;
                            break;
                        }
                        Ok(_) => {}
                        Err(_) => {
                            cleanup = cleanup.or(Some("the child was not reaped".to_string()));
                            break;
                        }
                    }
                }
            }
        }
        cancel.store(true, Ordering::SeqCst);
        if let Some(waiter) = waiter
            && (reaped || failure.is_none())
            && waiter.join().is_err()
        {
            cleanup = cleanup.or(Some(lost().to_string()));
        }
        if let Some(writer) = writer
            && (reaped || failure.is_none())
        {
            let _ = writer.join();
        }
        let mut drains_joined = 0;
        let [stdout, stderr] = drains.map(|drain| match drain.map(|d| d.join()) {
            Some(Ok(bytes)) => {
                drains_joined += 1;
                bytes
            }
            Some(Err(_)) => {
                cleanup = cleanup.take().or(Some(lost().to_string()));
                Vec::new()
            }
            None => Vec::new(),
        });
        let result = match (failure, cleanup, status) {
            (Some(why), cleanup, _) => {
                let mut text = watch_failure(&why, &command, pid, &ended, &stdout, &stderr);
                if let Some(c) = cleanup {
                    text.push_str(&format!("\ncleanup failed: {c}"));
                }
                Err(text)
            }
            (None, Some(c), _) => Err(watch_failure(
                &format!("cleanup failed: {c}"),
                &command,
                pid,
                &ended,
                &stdout,
                &stderr,
            )),
            (None, None, Some(status)) => Ok(Output {
                status,
                stdout,
                stderr,
            }),
            (None, None, None) => Err(lost().to_string()),
        };
        WatchedRun {
            result,
            pid: Some(pid),
            reaped,
            drains_joined,
            ended,
        }
    }
}

/// A one-line handshake from another process: a named pipe (a fifo) made at a new path in
/// `dir`, and the first line a writer writes there, read on a thread of its own. A child opens
/// the path for writing as a file, writes its line and closes it.
pub fn handshake(dir: &Path) -> io::Result<(PathBuf, mpsc::Receiver<String>)> {
    static NUMBER: AtomicUsize = AtomicUsize::new(0);
    let path = dir.join(format!(
        "handshake-{}",
        NUMBER.fetch_add(1, Ordering::SeqCst)
    ));
    let made = Command::new("mkfifo")
        .arg(&path)
        .stdin(Stdio::null())
        .status()?;
    if !made.success() {
        return Err(io::Error::other(format!(
            "mkfifo {}: {made}",
            path.display()
        )));
    }
    let (tx, rx) = mpsc::channel();
    let reading = path.clone();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let Ok(pipe) = File::open(&reading) else {
            return;
        };
        let mut line = String::new();
        if std::io::BufReader::new(pipe).read_line(&mut line).is_ok() {
            let _ = tx.send(line.trim_end().to_string());
        }
    });
    Ok((path, rx))
}

/// One row of the process table.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Proc {
    pid: u32,
    ppid: u32,
    pgid: u32,
    /// The start time `ps` gives: with the pid, the process's identity.
    start: String,
    zombie: bool,
    args: String,
}

/// The whole process table: `ps` with a fixed locale. A table that cannot be read is an error.
fn census() -> Result<Vec<Proc>, String> {
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,stat=,lstart=,args="])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("the process census did not run: {e}"))?;
    if !out.status.success() {
        return Err(format!("the process census failed: {}", out.status));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut all = vec![];
    for line in text.lines() {
        if let Some(p) = parse_proc(line) {
            all.push(p);
        }
    }
    if all.is_empty() {
        return Err("the process census listed nothing".to_string());
    }
    Ok(all)
}

/// One `ps` row: pid, ppid, pgid, stat, a five word start time, then the arguments as written.
fn parse_proc(line: &str) -> Option<Proc> {
    let mut words = vec![];
    let mut rest = line;
    for _ in 0..9 {
        let trimmed = rest.trim_start();
        let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        if end == 0 {
            return None;
        }
        words.push(&trimmed[..end]);
        rest = &trimmed[end..];
    }
    Some(Proc {
        pid: words[0].parse().ok()?,
        ppid: words[1].parse().ok()?,
        pgid: words[2].parse().ok()?,
        zombie: words[3].starts_with('Z'),
        start: words[4..9].join(" "),
        args: rest.trim().to_string(),
    })
}

/// A watched child: its pid, and its start time as `ps` gave it just after the spawn (`None` when
/// it could not be read).
struct Root {
    pid: u32,
    start: Option<String>,
}

/// The start time `ps` gives process `pid`, if it lists it.
fn start_of(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let words: Vec<&str> = text.split_whitespace().collect();
    (out.status.success() && words.len() == 5).then(|| words.join(" "))
}

/// Whether `args` runs a daemon of the project at `root`: `serve` with `--project <root>` exactly.
fn serves(args: &str, root: &Path) -> bool {
    let named = format!("--project {}", root.display());
    args.split(" serve ").count() > 1
        && args.match_indices(&named).any(|(at, _)| {
            args[at + named.len()..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
        })
}

/// The live processes of the tree of `root`: the child itself while it is the same process, the
/// other members of its process group (a group id is never reused while it has a member), every
/// descendant of these, and every daemon of a project under `roots` (that exact path on its
/// command line) with its descendants.
fn owned(table: &[Proc], root: &Root, roots: &[PathBuf]) -> Vec<Proc> {
    let live: Vec<&Proc> = table.iter().filter(|p| !p.zombie).collect();
    let mut paths: Vec<PathBuf> = roots.to_vec();
    for r in roots {
        if let Ok(c) = std::fs::canonicalize(r)
            && !paths.contains(&c)
        {
            paths.push(c);
        }
    }
    // the root's group is the root's while its leader is the root or gone, a zombie included: a
    // listed leader with another start took a pid its group no longer held, so the group is new
    let group_ours = match table.iter().find(|p| p.pid == root.pid) {
        None => true,
        Some(leader) => root.start.as_deref() == Some(leader.start.as_str()),
    };
    let mut set: BTreeSet<u32> = BTreeSet::new();
    for p in &live {
        let itself = p.pid == root.pid && root.start.as_deref() == Some(p.start.as_str());
        let member = group_ours && p.pgid == root.pid && p.pid != root.pid;
        let daemon = paths.iter().any(|r| serves(&p.args, r));
        if itself || member || daemon {
            set.insert(p.pid);
        }
    }
    loop {
        let before = set.len();
        for p in &live {
            if set.contains(&p.ppid) {
                set.insert(p.pid);
            }
        }
        if set.len() == before {
            break;
        }
    }
    set.remove(&std::process::id());
    live.into_iter()
        .filter(|p| set.contains(&p.pid))
        .cloned()
        .collect()
}

/// Sends `sig` to each of `procs` that is still the same process (its start time unchanged), and
/// to the groups that one of them leads. A process gone meanwhile is no error.
fn signal_owned(procs: &[Proc], sig: &str) -> Result<(), String> {
    if procs.is_empty() {
        return Ok(());
    }
    let now = census()?;
    let same: Vec<&Proc> = procs
        .iter()
        .filter(|p| {
            now.iter()
                .any(|q| q.pid == p.pid && q.start == p.start && !q.zombie)
        })
        .collect();
    let mut targets: Vec<String> = vec![];
    for p in &same {
        if p.pgid == p.pid && sig == "KILL" {
            targets.push(format!("-{}", p.pid));
        }
        targets.push(p.pid.to_string());
    }
    if targets.is_empty() {
        return Ok(());
    }
    Command::new("kill")
        .args(["-s", sig, "--"])
        .args(&targets)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("kill -s {sig} did not run: {e}"))?;
    Ok(())
}

/// Ends the tree of `root` ([`owned`]): freezes it until no new member appears, kills it, and
/// looks again until none of it lives, by `until`. The processes ended; an error when a census
/// fails or a member outlives `until`.
fn end_tree(root: &Root, roots: &[PathBuf], until: Instant) -> Result<Vec<u32>, String> {
    let mut known: Vec<Proc> = vec![];
    loop {
        let found = owned(&census()?, root, roots);
        let new: Vec<Proc> = found
            .into_iter()
            .filter(|p| !known.iter().any(|k| k.pid == p.pid && k.start == p.start))
            .collect();
        if new.is_empty() {
            break;
        }
        signal_owned(&new, "STOP")?;
        known.extend(new);
        if Instant::now() >= until {
            return Err("the tree kept growing".to_string());
        }
    }
    loop {
        signal_owned(&known, "KILL")?;
        let table = census()?;
        let alive: Vec<Proc> = known
            .iter()
            .filter(|p| {
                table
                    .iter()
                    .any(|q| q.pid == p.pid && q.start == p.start && !q.zombie)
            })
            .cloned()
            .chain(
                owned(&table, root, roots)
                    .into_iter()
                    .filter(|p| !known.iter().any(|k| k.pid == p.pid && k.start == p.start)),
            )
            .collect();
        if alive.is_empty() {
            return Ok(known.iter().map(|p| p.pid).collect());
        }
        for p in &alive {
            if !known.iter().any(|k| k.pid == p.pid && k.start == p.start) {
                known.push(p.clone());
            }
        }
        if Instant::now() >= until {
            return Err(format!(
                "processes {:?} still live after the cleanup bound",
                alive.iter().map(|p| p.pid).collect::<Vec<_>>()
            ));
        }
        std::thread::yield_now();
    }
}

/// The release target triple of this machine: macOS arm64 or Linux (GNU) amd64. Any other
/// machine is `Unsupported`.
pub fn release_target() -> io::Result<&'static str> {
    super::release_target_of(
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "gnu"),
    )
}

/// An absolute path to a device that is not a regular file and that a package input must refuse:
/// `/dev/tty` opens only with a controlling terminal, and missing or opened it is not regular.
#[cfg(test)]
pub(crate) fn device_input() -> &'static Path {
    Path::new("/dev/tty")
}

/// A command that writes exactly `text` to stdout and exits 0: a stand-in version probe.
#[cfg(test)]
pub(crate) fn print_command(text: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "printf '%s' \"$0\"", text]);
    cmd
}

/// The archive tool: `tar`, found on PATH.
pub fn tar_program() -> PathBuf {
    PathBuf::from("tar")
}

/// The PowerShell program: PowerShell 7 on Unix. Only the guide of the Windows target uses it,
/// and no Unix machine installs that target.
pub fn powershell_program() -> PathBuf {
    PathBuf::from("pwsh")
}

/// The directories the installed check puts on PATH after the version's `bin` directory.
pub fn smoke_path_dirs() -> Vec<PathBuf> {
    ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .map(PathBuf::from)
        .to_vec()
}

/// The largest `uname -srm` output the OS probe accepts, its LF included.
const UNAME_MAX: usize = 4096;

/// This machine's OS, kernel release and hardware name: `uname -srm`, run through
/// [`run_bounded`] with the release limits, without its final LF.
pub fn release_os() -> io::Result<String> {
    let mut cmd = Command::new("uname");
    cmd.arg("-srm");
    let out = run_bounded(cmd, None, RELEASE_CHILD_OUTPUT_MAX, RELEASE_CHILD_DEADLINE)?;
    if !out.status.success() {
        return Err(io::Error::other(format!("uname -srm: {}", out.status)));
    }
    os_from_uname(&out.stdout)
}

/// The text of `uname -srm` output: UTF-8, at most [`UNAME_MAX`] bytes, one line ending in LF.
fn os_from_uname(stdout: &[u8]) -> io::Result<String> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, format!("uname -srm {why}"));
    if stdout.len() > UNAME_MAX {
        return Err(bad("printed more than 4096 bytes"));
    }
    let text = std::str::from_utf8(stdout).map_err(|_| bad("printed text that is not UTF-8"))?;
    let line = text
        .strip_suffix('\n')
        .ok_or_else(|| bad("printed no final LF"))?;
    if line.is_empty() || line.contains('\n') {
        return Err(bad("did not print exactly one line"));
    }
    Ok(line.to_string())
}

/// `prefix` followed by the byte 0xFF: an environment value that is not Unicode, for the
/// refusal of a session identity read from the environment.
pub fn not_unicode(prefix: &str) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = prefix.as_bytes().to_vec();
    bytes.push(0xff);
    std::ffi::OsString::from_vec(bytes)
}

/// A command that runs the POSIX shell script `script` (`sh -c`), for a stub child process.
pub fn shell_script(script: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", script]);
    cmd
}

/// A command that does nothing and succeeds (`true`).
pub fn no_op_command() -> Command {
    Command::new("true")
}

/// The TCP ports that a listening socket of this process is bound to, on any address. Only
/// this process's own descriptors count: a connect cannot tell them apart from a copy that a
/// child holds between its fork and its exec ([`HeldFork`]). Linux reads `/proc/self/fd` and
/// the LISTEN rows of `/proc/net/tcp` and `/proc/net/tcp6`; elsewhere `lsof` lists them.
/// Panics if the listing fails.
#[cfg(target_os = "linux")]
pub fn tcp_listen_ports() -> BTreeSet<u16> {
    let mine: BTreeSet<String> = std::fs::read_dir("/proc/self/fd")
        .expect("list /proc/self/fd")
        .flatten()
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .filter_map(|link| link.to_str().map(str::to_string))
        .filter(|link| link.starts_with("socket:["))
        .collect();
    let mut ports = BTreeSet::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let text = match std::fs::read_to_string(table) {
            Ok(text) => text,
            // no tcp6 table: IPv6 is off
            Err(e) if table.ends_with('6') && e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => panic!("read {table}: {e}"),
        };
        for line in text.lines().skip(1) {
            // local address `ADDR:PORT` in hex, state (0A: LISTEN), inode
            let f: Vec<&str> = line.split_whitespace().collect();
            let (Some(local), Some(state), Some(inode)) = (f.get(1), f.get(3), f.get(9)) else {
                panic!("a short row in {table}: {line:?}");
            };
            if *state == "0A" && mine.contains(&format!("socket:[{inode}]")) {
                let port = local
                    .rsplit(':')
                    .next()
                    .and_then(|p| u16::from_str_radix(p, 16).ok())
                    .unwrap_or_else(|| panic!("no port in {table}: {line:?}"));
                ports.insert(port);
            }
        }
    }
    ports
}

/// The TCP ports that a listening socket of this process is bound to (see the Linux version).
#[cfg(not(target_os = "linux"))]
pub fn tcp_listen_ports() -> BTreeSet<u16> {
    let pid = std::process::id().to_string();
    let out = Command::new("lsof")
        .args([
            "-w",
            "-nP",
            "-a",
            "-p",
            &pid,
            "-iTCP",
            "-sTCP:LISTEN",
            "-Fn",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("cannot run lsof: {e}"));
    let text = String::from_utf8_lossy(&out.stdout);
    let ports: BTreeSet<u16> = text
        .lines()
        .filter_map(|l| l.strip_prefix('n'))
        .map(|name| {
            name.rsplit(':')
                .next()
                .and_then(|p| p.parse().ok())
                .unwrap_or_else(|| panic!("no port in lsof name {name:?}"))
        })
        .collect();
    // lsof exits 1 when it lists nothing
    assert!(
        out.status.success() || (ports.is_empty() && out.status.code() == Some(1)),
        "lsof failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    ports
}

/// The processes that hold a listening TCP socket bound to `port`, on any address: this
/// process, its children and any other process the test can see. A connect cannot tell this
/// after the last holder exits: macOS can still accept for a short time on a listener that no
/// process holds any more (seen under gate load). Linux matches the LISTEN rows of
/// `/proc/net/tcp` and `/proc/net/tcp6` against the socket links in `/proc/<pid>/fd`; elsewhere
/// `lsof` lists them. Panics if the listing fails.
#[cfg(target_os = "linux")]
pub fn tcp_listener_pids(port: u16) -> BTreeSet<u32> {
    let mut inodes = BTreeSet::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let text = match std::fs::read_to_string(table) {
            Ok(text) => text,
            // no tcp6 table: IPv6 is off
            Err(e) if table.ends_with('6') && e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => panic!("read {table}: {e}"),
        };
        for line in text.lines().skip(1) {
            // local address `ADDR:PORT` in hex, state (0A: LISTEN), inode
            let f: Vec<&str> = line.split_whitespace().collect();
            let (Some(local), Some(state), Some(inode)) = (f.get(1), f.get(3), f.get(9)) else {
                panic!("a short row in {table}: {line:?}");
            };
            let at = local
                .rsplit(':')
                .next()
                .and_then(|p| u16::from_str_radix(p, 16).ok())
                .unwrap_or_else(|| panic!("no port in {table}: {line:?}"));
            if *state == "0A" && at == port {
                inodes.insert(format!("socket:[{inode}]"));
            }
        }
    }
    let mut pids = BTreeSet::new();
    if inodes.is_empty() {
        return pids;
    }
    for entry in std::fs::read_dir("/proc").expect("list /proc").flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        // a process that exits meanwhile, or another user's, lists nothing
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        if fds
            .flatten()
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .any(|link| link.to_str().is_some_and(|l| inodes.contains(l)))
        {
            pids.insert(pid);
        }
    }
    pids
}

/// The processes that hold a listening TCP socket bound to `port` (see the Linux version).
#[cfg(not(target_os = "linux"))]
pub fn tcp_listener_pids(port: u16) -> BTreeSet<u32> {
    let out = Command::new("lsof")
        .args(["-w", "-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fp"])
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("cannot run lsof: {e}"));
    let text = String::from_utf8_lossy(&out.stdout);
    let pids: BTreeSet<u32> = text
        .lines()
        .filter_map(|l| l.strip_prefix('p'))
        .map(|p| {
            p.parse()
                .unwrap_or_else(|_| panic!("no pid in lsof line {p:?}"))
        })
        .collect();
    // lsof exits 1 when it lists nothing
    assert!(
        out.status.success() || (pids.is_empty() && out.status.code() == Some(1)),
        "lsof failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    pids
}

/// A child of this process held between its fork and its exec. Until then it holds a copy of
/// every descriptor this process had open at the fork, close-on-exec ones too: a listener
/// this process closes in that time still accepts. [`HeldFork::release`] lets it exec `true`
/// and waits for it; a drop does the same.
pub struct HeldFork {
    /// The child's process id, which it reports once held.
    pid: u32,
    /// This process's end of the socket pair the child waits on.
    ctl: UnixStream,
    /// The thread that spawns and waits for the child: a spawn returns only after the exec.
    waiter: Option<std::thread::JoinHandle<io::Result<ExitStatus>>>,
}

/// Forks a [`HeldFork`] and returns once the child is held; panics if it does not report
/// within 10 seconds.
pub fn fork_held_before_exec() -> HeldFork {
    let (ctl, held) = UnixStream::pair().expect("a socket pair");
    let mut cmd = no_op_command();
    #[allow(unsafe_code)]
    // SAFETY: the hook runs in the forked child before its exec. It only reads its process id,
    // writes it and reads one byte on a socket the child inherited: plain system calls, with no
    // allocation and no lock.
    unsafe {
        cmd.pre_exec(move || {
            io::Write::write_all(&mut &held, &std::process::id().to_le_bytes())?;
            let mut go = [0u8; 1];
            (&held).read_exact(&mut go)
        });
    }
    let waiter = std::thread::spawn(move || cmd.status());
    ctl.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a read timeout");
    let mut forked = [0u8; 4];
    (&ctl)
        .read_exact(&mut forked)
        .expect("the child reports that it is held");
    HeldFork {
        pid: u32::from_le_bytes(forked),
        ctl,
        waiter: Some(waiter),
    }
}

impl HeldFork {
    /// The held child's process id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Lets the child exec and exit; its exit status.
    pub fn release(mut self) -> ExitStatus {
        self.finish().expect("the held child ran")
    }

    fn finish(&mut self) -> io::Result<ExitStatus> {
        let waiter = self.waiter.take().expect("not released yet");
        io::Write::write_all(&mut &self.ctl, b"g")?;
        waiter
            .join()
            .map_err(|_| io::Error::other("the waiter panicked"))?
    }
}

impl Drop for HeldFork {
    fn drop(&mut self) {
        if self.waiter.is_some() {
            let _ = self.finish();
        }
    }
}

/// A fake SSH agent that records connections: a Unix socket listener (set its path as
/// `SSH_AUTH_SOCK` for a child) that accepts each connection, counts it and closes it at once,
/// so a client that waits for a reply gets end of file instead of hanging.
pub struct RecordingAgent {
    _dir: tempfile::TempDir,
    path: PathBuf,
    listener: Arc<UnixListener>,
    count: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RecordingAgent {
    /// Binds a new socket in a fresh directory under [`short_tmp_root`] and starts accepting.
    pub fn start() -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("rdy-agent-")
            .tempdir_in(short_tmp_root())?;
        let path = dir.path().join("agent.sock");
        let listener = Arc::new(UnixListener::bind(&path)?);
        listener.set_nonblocking(true)?;
        let count = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (listener, count, stop) = (listener.clone(), count.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if !accept_pending(&listener, &count) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
            })
        };
        Ok(Self {
            _dir: dir,
            path,
            listener,
            count,
            stop,
            thread: Some(thread),
        })
    }

    /// The socket's path, for `SSH_AUTH_SOCK`.
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// The number of connections so far, including any still waiting to be accepted.
    pub fn connections(&self) -> usize {
        accept_pending(&self.listener, &self.count);
        self.count.load(Ordering::SeqCst)
    }
}

impl Drop for RecordingAgent {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Accepts, counts and closes every waiting connection; whether there was one.
fn accept_pending(listener: &UnixListener, count: &AtomicUsize) -> bool {
    let mut any = false;
    while let Ok((stream, _)) = listener.accept() {
        count.fetch_add(1, Ordering::SeqCst);
        drop(stream);
        any = true;
    }
    any
}

/// A test SSH agent on a Unix socket (set its path as `SSH_AUTH_SOCK` for a child): it serves
/// the agent protocol's identities and sign requests from an in-memory [`SigningAgent`], one
/// request per connection, as rdy's caller agent sends them, and counts the requests it served.
/// Any other request, or a signer error, is answered with the bare agent failure.
///
/// [`SigningAgent`]: rdy_engine::signing_crypto::SigningAgent
pub struct SocketAgent {
    _dir: tempfile::TempDir,
    path: PathBuf,
    served: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SocketAgent {
    /// Binds a new socket in a fresh directory under [`short_tmp_root`] and serves `signer`.
    pub fn start(signer: Arc<dyn rdy_engine::signing_crypto::SigningAgent>) -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("rdy-sagent-")
            .tempdir_in(short_tmp_root())?;
        let path = dir.path().join("agent.sock");
        let listener = UnixListener::bind(&path)?;
        let served = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (served, stop) = (served.clone(), stop.clone());
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(mut conn) = conn else { continue };
                    let Some(packet) = agent_reply(&mut conn, &*signer) else {
                        continue;
                    };
                    // counted before the reply is written: once the caller reads the reply,
                    // the count already holds its request (counting after the write raced
                    // with a test that reads the count as soon as its call returned)
                    served.fetch_add(1, Ordering::SeqCst);
                    let _ = std::io::Write::write_all(&mut conn, &packet);
                }
            })
        };
        Ok(Self {
            _dir: dir,
            path,
            served,
            stop,
            thread: Some(thread),
        })
    }

    /// The socket's path, for `SSH_AUTH_SOCK`.
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// The requests answered so far (a failure reply counts too); a request is counted before
    /// its reply is written, so a caller that has read a reply sees it counted.
    pub fn requests(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

impl Drop for SocketAgent {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // wake the blocked accept, which then sees the stop flag
        drop(std::os::unix::net::UnixStream::connect(&self.path));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Reads one request on `conn` and builds its reply packet; `None` when no request was read.
fn agent_reply(
    conn: &mut std::os::unix::net::UnixStream,
    signer: &dyn rdy_engine::signing_crypto::SigningAgent,
) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut len = [0u8; 4];
    conn.read_exact(&mut len).ok()?;
    let mut body = vec![0u8; super::agent_wire::request_len(len)?];
    conn.read_exact(&mut body).ok()?;
    Some(super::agent_wire::reply_packet(&body, signer))
}

/// Test helpers that the release module's tests share: named pipes for readiness, and hang
/// guards (never speed checks).
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Makes a named pipe at `path`: a test's readiness channel from a child.
    pub(crate) fn fifo(path: &Path) {
        let made = Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(made.success(), "mkfifo {}", path.display());
    }

    /// Reads one line from the named pipe at `path` on a thread of its own; the line arrives on
    /// the returned channel. The open blocks until the child opens the pipe to write.
    pub(crate) fn fifo_line(path: PathBuf) -> std::sync::mpsc::Receiver<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            let pipe = File::open(&path).expect("open the fifo");
            let mut line = String::new();
            std::io::BufReader::new(pipe)
                .read_line(&mut line)
                .expect("read the fifo");
            let _ = tx.send(line.trim_end().to_string());
        });
        rx
    }

    /// Binds a Unix socket at `path`: a file that is not regular and that no `open` can open.
    /// The socket file stays at `path` after the listener is dropped.
    pub(crate) fn unix_socket(path: &Path) -> std::os::unix::net::UnixListener {
        std::os::unix::net::UnixListener::bind(path).expect("bind a unix socket")
    }

    /// A hang guard: `f` on a thread, which must end within a minute (not a speed check).
    pub(crate) fn within_a_minute<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        // the test's own name, which a failure of the work names
        let mut thread = std::thread::Builder::new();
        if let Some(name) = std::thread::current().name() {
            thread = thread.name(name.to_string());
        }
        thread
            .spawn(move || {
                let _ = tx.send(f());
            })
            .expect("a thread");
        rx.recv_timeout(Duration::from_secs(60))
            .expect("the bounded run did not end within 60 s")
    }

    /// A hang guard for a process that a kill already ended: it may need a moment to leave the
    /// process table. Not a speed check.
    pub(crate) fn eventually(what: &str, done: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < until, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;
    use std::time::{Duration, Instant};

    #[test]
    fn tgs2_stop_sends_term_then_kill_after_the_grace() {
        // a child that obeys TERM ends at once
        let group = ProcessGroup::new().expect("group");
        let mut child = group
            .spawn(Command::new("sleep").arg("30"))
            .expect("spawn sleep");
        group.stop(Duration::from_secs(10)).expect("stop");
        let status = child.wait().expect("reap");
        // signal 15, not 9: TERM ended it before the grace ran out (no wall-clock bound)
        assert_eq!(status.signal(), Some(15), "{status:?}");
        // a child that ignores TERM is killed once the grace has passed
        let group = ProcessGroup::new().expect("group");
        let mut child = group
            .spawn(
                shell_script("trap '' TERM; echo ready; while :; do sleep 1; done")
                    .stdout(Stdio::piped()),
            )
            .expect("spawn the shell");
        // the shell says `ready` once its trap is set
        let mut ready = [0u8; 6];
        child
            .stdout
            .take()
            .expect("piped stdout")
            .read_exact(&mut ready)
            .expect("read ready");
        assert_eq!(&ready, b"ready\n");
        let start = Instant::now();
        group.stop(Duration::from_millis(500)).expect("stop");
        let status = child.wait().expect("reap");
        assert_eq!(status.signal(), Some(9), "{status:?}");
        assert!(start.elapsed() >= Duration::from_millis(500));
    }

    #[test]
    fn ps9_short_tmp_root_is_tmp() {
        // `/tmp`, unless the gate named its own temp root
        let want = std::env::var_os(super::super::SHORT_TMP_VAR)
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
        assert_eq!(short_tmp_root(), want);
    }

    #[test]
    fn ps9_a_child_runs_then_exits_after_kill_hard() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        own_process_group(&mut cmd);
        let mut child = cmd.spawn().expect("spawn sleep");
        let pid = child.id();
        assert!(process_running(pid), "the child is running");
        assert!(!process_exited(pid), "the child has not exited");
        kill_hard(pid);
        let status = child.wait().expect("reap the child");
        assert_eq!(
            status.signal(),
            Some(9),
            "the child was killed by SIGKILL, not left to finish ({status:?})"
        );
        let until = Instant::now() + Duration::from_secs(10);
        while !process_exited(pid) {
            assert!(Instant::now() < until, "the child did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(process_exited(pid));
    }

    #[test]
    fn pre3_is_empty_dir_lists_the_open_directory_in_process() {
        let root = tempfile::tempdir().expect("tempdir");
        let a = root.path().join("a");
        std::fs::create_dir(&a).expect("mkdir");
        let dir = open_dir(&a).expect("open");
        let starts = runner_starts();
        assert!(
            is_empty_dir(&dir).expect("list"),
            "a new directory is empty"
        );
        assert!(is_empty_dir(&dir).expect("list"), "the same answer again");
        // the open directory is listed, not its old path: moved, with a full directory in its
        // place, it is still empty
        let b = root.path().join("b");
        std::fs::rename(&a, &b).expect("rename");
        std::fs::create_dir(&a).expect("mkdir");
        std::fs::write(a.join("theirs"), b"x").expect("write");
        assert!(is_empty_dir(&dir).expect("list"), "moved, still empty");
        // a hidden file or a directory in it is an entry
        std::fs::write(b.join(".hidden"), b"x").expect("write");
        assert!(!is_empty_dir(&dir).expect("list"), "a hidden file");
        std::fs::remove_file(b.join(".hidden")).expect("rm");
        std::fs::create_dir(b.join("sub")).expect("mkdir");
        assert!(!is_empty_dir(&dir).expect("list"), "a directory");
        assert_eq!(runner_starts(), starts, "no process was started");
    }

    #[test]
    fn ps9_a_private_log_is_0600() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("log");
        let f = open_private_log(&path).expect("open the log");
        let mode = f.metadata().expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        open_private_log(&path).expect("open the log again (append)");
    }

    #[test]
    fn wx33b_a_link_a_user_made_is_followed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        let link = dir.path().join("link");
        symlink(&real, &link).expect("symlink");
        assert!(!follow_refused(&link));
        assert!(!follow_refused(&link.join("new")));
    }

    #[test]
    fn ps9_symlink_makes_a_link() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        std::fs::write(&target, b"x").expect("write");
        let link = dir.path().join("link");
        symlink(&target, &link).expect("symlink");
        assert_eq!(std::fs::read_link(&link).expect("read_link"), target);
        assert!(no_op_command().status().expect("run true").success());
    }

    #[test]
    fn ha1_a_shell_script_command_runs_its_script() {
        let out = shell_script("read l; printf '%s|%s' \"$l\" done")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write;
                c.stdin.take().expect("stdin").write_all(b"line\n")?;
                c.wait_with_output()
            })
            .expect("run the script");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "line|done");
    }

    #[test]
    fn sig2_a_recording_agent_counts_each_connection() {
        let agent = RecordingAgent::start().expect("start the agent");
        assert_eq!(agent.connections(), 0, "no connection yet");
        drop(std::os::unix::net::UnixStream::connect(agent.socket_path()).expect("connect"));
        let mut held =
            std::os::unix::net::UnixStream::connect(agent.socket_path()).expect("connect");
        // a client that waits for a reply gets end of file, not a hang
        let mut buf = [0u8; 1];
        assert_eq!(
            crate::http::read_retry(&mut held, &mut buf).expect("read"),
            0
        );
        assert_eq!(agent.connections(), 2);
    }

    #[test]
    fn pre1_private_dir_is_removed_when_it_cannot_be_opened() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("keep"), b"sentinel\n").expect("sentinel");
        let parent = open_dir(tmp.path()).expect("open the parent");
        let out = tmp.path().join("out");
        let refused: &OpenMadeDir = &|_, _| Err(io::Error::from(io::ErrorKind::PermissionDenied));
        // the umask path: the mode is given back, then the reopen fails
        let reopen_fails: &OpenMadeDir = &|p, n| {
            rdy_store::pio::set_mode_at(p, n, 0o700)?;
            Err(io::Error::other("the reopen failed"))
        };
        for (what, open) in [("open", refused), ("set mode, then reopen", reopen_fails)] {
            let got = create_private_dir_with(&parent, "out".as_ref(), open);
            assert!(got.is_err(), "{what}: the failure is the result");
            assert_eq!(
                std::fs::symlink_metadata(&out).map_err(|e| e.kind()).err(),
                Some(io::ErrorKind::NotFound),
                "{what}: the new OUT is gone"
            );
            assert_eq!(
                std::fs::read(tmp.path().join("keep")).expect("keep"),
                b"sentinel\n"
            );
            // and the next run can make OUT again
            create_private_dir_at(&parent, "out".as_ref()).expect("make OUT again");
            std::fs::remove_dir(&out).expect("rmdir OUT");
        }
        // a directory that was already there is AlreadyExists and stays
        std::fs::create_dir(&out).expect("occupy OUT");
        let got = create_private_dir_with(&parent, "out".as_ref(), refused);
        assert_eq!(
            got.err().map(|e| e.kind()),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert!(out.is_dir(), "an existing OUT is never removed");
    }

    #[test]
    fn pre1_open_input_calls_an_unopenable_nonregular_file_invalid_input() {
        let tmp = tempfile::tempdir_in(short_tmp_root()).expect("tempdir");
        let sock = tmp.path().join("sock");
        let _listener = unix_socket(&sock);
        let fifo_path = tmp.path().join("fifo");
        fifo(&fifo_path);
        set_mode(&fifo_path, 0o000).expect("chmod the fifo");
        for (what, path) in [
            ("a socket", &sock),
            ("a fifo without read access", &fifo_path),
        ] {
            let got = open_input(path);
            assert_eq!(
                got.as_ref().err().map(io::Error::kind),
                Some(io::ErrorKind::InvalidInput),
                "{what}: {got:?}"
            );
        }
        // an unreadable regular file is a file operation failure, not an invalid input
        if rdy_store::pio::own_uid() != 0 {
            let locked = tmp.path().join("locked");
            std::fs::write(&locked, b"x").expect("write");
            set_mode(&locked, 0o000).expect("chmod");
            assert_eq!(
                open_input(&locked).err().map(|e| e.kind()),
                Some(io::ErrorKind::PermissionDenied)
            );
        }
    }

    /// Whether process group `pgid` still has a member that is not a zombie.
    fn group_has_live_member(pgid: u32) -> bool {
        let out = Command::new("ps")
            .args(["-A", "-o", "pgid=,stat="])
            .output()
            .expect("run ps");
        let want = pgid.to_string();
        String::from_utf8_lossy(&out.stdout).lines().any(|l| {
            let mut f = l.split_whitespace();
            f.next() == Some(want.as_str()) && f.next().is_some_and(|s| !s.starts_with('Z'))
        })
    }

    #[test]
    fn pre1_bounded_runner_caps_both_streams_and_reaps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ready = dir.path().join("ready");
        fifo(&ready);
        let descendant = fifo_line(ready.clone());
        // A descendant holds both pipes. The child names it on the readiness pipe, then writes
        // 600 bytes to each stream (each under the cap of 1000, both together over it) and
        // keeps running: only the cap can end it.
        let mut cmd = shell_script(
            "sleep 1000 & echo $! > \"$0\"; head -c 600 /dev/zero; head -c 600 /dev/zero >&2; \
             exec sleep 1000",
        );
        cmd.arg(&ready);
        let run = within_a_minute(move || run_bounded_inner(cmd, None, None, 1000, None, drop));
        let err = run.result.expect_err("1200 bytes pass a cap of 1000");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert_eq!(run.retained, 1000, "the bytes kept stop at the cap");
        assert_eq!(run.drains_joined, 2, "both drains were joined");
        let pid = run.pid.expect("the child started");
        assert!(process_exited(pid), "the direct child was reaped");
        let descendant: u32 = descendant
            .recv_timeout(Duration::from_secs(10))
            .expect("the child signalled readiness")
            .parse()
            .expect("a pid");
        eventually("the descendant exited", || process_exited(descendant));
        eventually("the group has no live member", || {
            !group_has_live_member(pid)
        });

        // A descendant that holds the pipes after its parent exits leaves no drain behind.
        let run = within_a_minute(|| {
            run_bounded_inner(
                shell_script("sleep 1000 & echo $!"),
                None,
                None,
                1000,
                None,
                drop,
            )
        });
        let out = run.result.expect("the child exits 0");
        assert!(out.status.success());
        assert_eq!(run.drains_joined, 2);
        let descendant: u32 = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .expect("a pid");
        eventually("the descendant exited", || process_exited(descendant));
        let pid = run.pid.expect("the child started");
        eventually("the group has no live member", || {
            !group_has_live_member(pid)
        });

        // At the cap both streams are kept whole, and a nonzero status is an Output.
        let out = within_a_minute(|| {
            run_bounded(
                shell_script("printf out; printf err >&2; exit 3"),
                None,
                6,
                Duration::from_secs(600),
            )
        })
        .expect("6 bytes fit a cap of 6");
        assert_eq!(
            (out.stdout.as_slice(), out.stderr.as_slice()),
            (&b"out"[..], &b"err"[..])
        );
        assert_eq!(out.status.code(), Some(3));
        // One byte over, split across the streams.
        let err = within_a_minute(|| {
            run_bounded(
                shell_script("printf out; printf errs >&2"),
                None,
                6,
                Duration::from_secs(600),
            )
        })
        .expect_err("7 bytes pass a cap of 6");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");

        // stdin comes from the given file; a child that cannot start keeps its error kind.
        let input = dir.path().join("input");
        std::fs::write(&input, b"line\n").expect("write the input");
        let file = File::open(&input).expect("open the input");
        let out = within_a_minute(move || {
            run_bounded(
                shell_script("read l; printf '%s' \"$l\""),
                Some(file),
                100,
                Duration::from_secs(600),
            )
        })
        .expect("read stdin");
        assert_eq!(out.stdout, b"line");
        let err = run_bounded(
            Command::new("/nonexistent/rdy-qa-no-such-program"),
            None,
            100,
            Duration::from_secs(600),
        )
        .expect_err("no such program");
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
        assert_eq!(
            kill_process_group(0).expect_err("PID 0 is refused").kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn pre1_bounded_runner_writes_stdout_through_a_handle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("archive");
        let file = File::create_new(&path).expect("create");
        // The name is taken over before the child runs: its stdout still reaches the file the
        // handle opened, and the newcomer keeps its bytes.
        std::fs::rename(&path, dir.path().join("moved")).expect("move");
        std::fs::write(&path, b"newcomer\n").expect("newcomer");
        let out = within_a_minute(move || {
            run_bounded_to(
                shell_script("printf 'archive bytes over the cap'; printf err >&2"),
                None,
                file,
                3,
                Duration::from_secs(600),
            )
        })
        .expect("stderr fits a cap of 3");
        assert!(out.status.success());
        assert!(out.stdout.is_empty(), "stdout went to the file");
        assert_eq!(out.stderr, b"err");
        assert_eq!(
            std::fs::read(dir.path().join("moved")).expect("read"),
            b"archive bytes over the cap"
        );
        assert_eq!(std::fs::read(&path).expect("read"), b"newcomer\n");

        // stderr alone counts against the cap, and only its drain runs.
        let file = File::create_new(dir.path().join("second")).expect("create");
        let run = within_a_minute(move || {
            run_bounded_inner(
                shell_script("printf errs >&2"),
                None,
                Some(file),
                3,
                None,
                drop,
            )
        });
        let err = run.result.expect_err("4 bytes pass a cap of 3");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert_eq!(run.drains_joined, 1, "one drain, for stderr");
        assert_eq!(run.retained, 3);
    }

    #[test]
    fn pre1_bounded_runner_timeout_cleans_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ready = dir.path().join("ready");
        fifo(&ready);
        // A child with a descendant signals readiness, then runs until it is stopped. The run
        // has no deadline of its own: only the injected expiry can end it.
        let mut cmd = shell_script("sleep 1000 & echo ready > \"$0\"; exec sleep 1000");
        cmd.arg(&ready);
        let (seen_tx, seen) = std::sync::mpsc::channel();
        let run = within_a_minute(move || {
            run_bounded_inner(cmd, None, None, 1 << 20, None, move |expiry| {
                std::thread::spawn(move || {
                    let line = fifo_line(ready)
                        .recv_timeout(Duration::from_secs(30))
                        .unwrap_or_default();
                    let _ = seen_tx.send(line);
                    expiry.expire();
                });
            })
        });
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(10)).as_deref(),
            Ok("ready"),
            "the expiry came after the readiness signal"
        );
        let err = run.result.expect_err("the injected expiry ends the run");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert_eq!(run.drains_joined, 2, "both drains were joined");
        let pid = run.pid.expect("the child started");
        assert!(process_exited(pid), "the direct child was reaped");
        eventually("the group has no live member", || {
            !group_has_live_member(pid)
        });
    }

    /// SIGKILLs process `pid` when dropped: a test's escaped process never outlives the test.
    struct KillOnDrop(u32);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = Command::new("kill")
                .args(["-9", &self.0.to_string()])
                .stderr(Stdio::null())
                .status();
        }
    }

    /// The watchdog owns the root's process group only while that group can still be the root's:
    /// its leader is the root itself or gone (a group id is never reused while it has a member).
    /// Once the root is reaped, a new process that took its pid and leads a group of its own,
    /// another lane's, is neither owned nor are its members.
    #[test]
    fn r700h_watchdog_spares_a_group_that_reused_the_root_pid() {
        let row = |pid: u32, ppid: u32, pgid: u32, start: &str| Proc {
            pid,
            ppid,
            pgid,
            start: start.to_string(),
            zombie: false,
            args: format!("p{pid}"),
        };
        let root = Root {
            pid: 500,
            start: Some("Tue Dec  8 01:00:00 2026".to_string()),
        };
        let pids = |table: &[Proc]| -> Vec<u32> {
            owned(table, &root, &[]).iter().map(|p| p.pid).collect()
        };
        // the root's own group: the root, a member and the member's child
        let ours = [
            row(500, 1, 500, "Tue Dec  8 01:00:00 2026"),
            row(501, 500, 500, "Tue Dec  8 01:00:01 2026"),
            row(502, 501, 502, "Tue Dec  8 01:00:02 2026"),
        ];
        assert_eq!(pids(&ours), [500, 501, 502]);
        // the root reaped: its group lives on in its members, and is still the root's
        assert_eq!(pids(&ours[1..]), [501, 502]);
        // the pid reused by another lane's group leader: nothing of that group is ours
        let reused = [
            row(500, 1, 500, "Tue Dec  8 01:05:00 2026"),
            row(503, 500, 500, "Tue Dec  8 01:05:01 2026"),
            row(504, 1, 500, "Tue Dec  8 01:05:02 2026"),
        ];
        assert_eq!(pids(&reused), Vec::<u32>::new());
    }

    /// The watchdog's expiry ends the whole tree of a watched command and fails the run with the
    /// test's name, the command and what the streams held; an ordinary run keeps its output. The
    /// children say they stand on a named pipe, and the expiry is injected through the run's own
    /// seam: nothing waits for a time.
    #[test]
    fn r700h_watchdog_expiry_reaps_the_tree() {
        let name = std::thread::current().name().unwrap().to_string();
        let group = ProcessGroup::new().unwrap();

        // ordinary completion: the output and the input, whole
        let mut cmd = shell_script("cat; printf err >&2");
        let run = group.watched(&mut cmd, Some(b"in put"), &[], drop);
        let out = run.result.expect("an ordinary run");
        assert!(out.status.success());
        assert_eq!(
            (out.stdout.as_slice(), out.stderr.as_slice()),
            (&b"in put"[..], &b"err"[..])
        );
        assert!(run.reaped);
        assert_eq!(run.drains_joined, 2);
        assert!(run.ended.is_empty());

        // a blocked child whose grandchild holds the output, and a child that exited while its
        // descendant still holds it
        for exits in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            fifo(&ready);
            let tail = if exits { "exit 0" } else { "wait" };
            let mut cmd = shell_script(&format!(
                "printf partial; sleep 100000 & echo \"$$ $!\" > \"$1\"; {tail}"
            ));
            cmd.arg("sh").arg(&ready);
            let (seen_tx, seen) = std::sync::mpsc::channel();
            let run = within_a_minute(move || {
                let group = ProcessGroup::new().unwrap();
                group.watched(&mut cmd, None, &[], move |expiry| {
                    std::thread::spawn(move || {
                        // a hang guard: the run itself has a minute
                        let line = fifo_line(ready)
                            .recv_timeout(Duration::from_secs(60))
                            .unwrap_or_default();
                        let _ = seen_tx.send(line);
                        if exits {
                            expiry.expire_once_exited();
                        } else {
                            expiry.expire();
                        }
                    });
                })
            });
            let line = seen.recv().unwrap();
            let pids: Vec<u32> = line
                .split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect();
            let [child, grandchild] = pids[..] else {
                panic!("the readiness line named {line:?}");
            };
            let err = run.result.expect_err("the expiry fails the run");
            for part in [
                format!("watchdog: {name}"),
                "passed the watchdog's 600 s".to_string(),
                "sleep 100000".to_string(),
                "stdout so far:\npartial".to_string(),
                format!("process {child}"),
            ] {
                assert!(err.contains(&part), "{part:?} in {err}");
            }
            assert_eq!(run.pid, Some(child));
            assert!(run.reaped, "the child was reaped");
            assert_eq!(run.drains_joined, 2, "both readers were joined");
            assert!(run.ended.contains(&grandchild), "{:?}", run.ended);
            assert_eq!(run.ended.contains(&child), !exits, "{:?}", run.ended);
            assert!(process_exited(child) && process_exited(grandchild));
        }
    }

    #[test]
    fn pre1_bounded_runner_timeout_cleans_up_after_an_escaped_pipe_holder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (ready, go) = (dir.path().join("ready"), dir.path().join("go"));
        fifo(&ready);
        fifo(&go);
        // A descendant leaves the child's process group, keeps stdout and stderr, and names
        // itself and the child on the readiness pipe. The child then waits for the go signal
        // and exits, so only the escaped process holds the pipes. The run has no deadline of
        // its own: only the injected expiry can end it.
        let mut cmd = shell_script(
            "perl -e 'setpgrp(0, 0) or die; open(my $f, \">\", $ARGV[0]) or die; \
             print $f \"$$ $ARGV[1]\\n\"; close $f; sleep 1000' \"$0\" $$ & \
             read go < \"$1\"; exit 0",
        );
        cmd.arg(&ready).arg(&go);
        let (seen_tx, seen) = std::sync::mpsc::channel();
        let run = within_a_minute(move || {
            run_bounded_inner(cmd, None, None, 1 << 20, None, move |expiry| {
                std::thread::spawn(move || {
                    let line = fifo_line(ready)
                        .recv_timeout(Duration::from_secs(30))
                        .unwrap_or_default();
                    let pids: Vec<u32> = line
                        .split_whitespace()
                        .filter_map(|p| p.parse().ok())
                        .collect();
                    let _ = seen_tx.send(pids.clone());
                    if let [_, child] = pids[..] {
                        use std::io::Write;
                        let _ = File::options()
                            .write(true)
                            .open(&go)
                            .and_then(|mut g| g.write_all(b"go\n"));
                        eventually("the direct child exited", || process_exited(child));
                    }
                    expiry.expire();
                });
            })
        });
        let pids = seen
            .recv_timeout(Duration::from_secs(10))
            .expect("the child signalled readiness");
        let [escaped, child] = pids[..] else {
            panic!("the readiness line named {pids:?}");
        };
        let _escaped = KillOnDrop(escaped);
        let err = run.result.expect_err("the injected expiry ends the run");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert_eq!(run.drains_joined, 2, "both drains were joined");
        assert_eq!(run.pid, Some(child));
        assert!(process_exited(child), "the direct child was reaped");
        assert!(
            process_running(escaped),
            "the run ended while the escaped process still holds the pipes"
        );
    }

    #[test]
    fn pre1_bounded_runner_cleanup_failure_overrides() {
        let status = Command::new("true").status().expect("run true");
        let err = |kind| Some(io::Error::new(kind, "x"));
        let kind = |r: io::Result<Output>| r.expect_err("a failed run").kind();
        // A cleanup failure is the result, whatever the run found before it, and keeps its kind.
        for failure in [
            None,
            err(io::ErrorKind::InvalidData),
            err(io::ErrorKind::TimedOut),
        ] {
            assert_eq!(
                kind(settle(
                    failure,
                    err(io::ErrorKind::PermissionDenied),
                    Some(status),
                    vec![],
                    vec![]
                )),
                io::ErrorKind::PermissionDenied
            );
        }
        assert_eq!(
            kind(settle(
                err(io::ErrorKind::TimedOut),
                None,
                None,
                vec![],
                vec![]
            )),
            io::ErrorKind::TimedOut
        );
        let out = settle(None, None, Some(status), b"o".to_vec(), b"e".to_vec()).expect("a run");
        assert_eq!((out.stdout, out.stderr), (b"o".to_vec(), b"e".to_vec()));
        assert!(settle(None, None, None, vec![], vec![]).is_err());
    }

    #[test]
    fn pre1_native_release_facts_stay_in_the_platform_seam() {
        use crate::platform::release_target_of;
        assert_eq!(
            release_target_of("macos", "aarch64", false).expect("macOS arm64"),
            "aarch64-apple-darwin"
        );
        assert_eq!(
            release_target_of("linux", "x86_64", true).expect("Linux amd64"),
            "x86_64-unknown-linux-gnu"
        );
        for (os, arch, gnu) in [
            ("linux", "aarch64", true),
            ("macos", "x86_64", false),
            ("linux", "x86_64", false),
            ("windows", "x86_64", true),
        ] {
            let err = release_target_of(os, arch, gnu).expect_err("no release target");
            assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{os}/{arch}");
        }
        match release_target() {
            Ok(t) => assert!(
                ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"].contains(&t),
                "{t}"
            ),
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::Unsupported, "{e}"),
        }

        assert_eq!(
            os_from_uname(b"Darwin 25.6.0 arm64\n").expect("one line"),
            "Darwin 25.6.0 arm64"
        );
        let longest = format!("{}\n", "a".repeat(4095));
        assert_eq!(
            os_from_uname(longest.as_bytes()).expect("4096 bytes"),
            "a".repeat(4095)
        );
        let too_long = format!("{}\n", "a".repeat(4096));
        for bad in [
            &b"Darwin \xff arm64\n"[..],
            b"Darwin 25.6.0 arm64",
            b"Darwin\n25.6.0\n",
            b"\n",
            b"",
            too_long.as_bytes(),
        ] {
            let err = os_from_uname(bad).expect_err("malformed probe output");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{bad:?}");
        }
        let os = release_os().expect("uname -srm");
        assert!(!os.is_empty() && !os.contains('\n'), "{os:?}");

        // The release module and its command keep no target conditional of their own.
        for (file, text) in [
            ("release_install.rs", include_str!("../release_install.rs")),
            (
                "bin/qa-release-package.rs",
                include_str!("../bin/qa-release-package.rs"),
            ),
        ] {
            for token in [
                "cfg(target",
                "target_os",
                "target_arch",
                "target_env",
                "env::consts",
            ] {
                assert!(!text.contains(token), "{file} holds {token}");
            }
        }
        // The release files name no design block.
        let block = regex::Regex::new(r"\b(D|tb|FW)-[0-9A-Z]{2,}").expect("regex");
        for (file, text) in [
            ("release_install.rs", include_str!("../release_install.rs")),
            (
                "bin/qa-release-package.rs",
                include_str!("../bin/qa-release-package.rs"),
            ),
            (
                "tests/release/release_package.rs",
                include_str!("../../tests/release/release_package.rs"),
            ),
            (
                "tests/release/main.rs",
                include_str!("../../tests/release/main.rs"),
            ),
        ] {
            let found: Vec<&str> = block.find_iter(text).map(|m| m.as_str()).collect();
            assert!(found.is_empty(), "{file} names {found:?}");
        }
        // Nor does the runner's own text in this file.
        let runner = include_str!("unix.rs");
        let runner = &runner[runner
            .find("pub const RELEASE_CHILD_OUTPUT_MAX")
            .expect("runner")
            ..runner.find("pub fn shell_script").expect("runner end")];
        let found: Vec<&str> = block.find_iter(runner).map(|m| m.as_str()).collect();
        assert!(found.is_empty(), "the runner names {found:?}");

        let dir = tempfile::tempdir().expect("tempdir");
        let f = dir.path().join("f");
        std::fs::write(&f, b"x").expect("write");
        set_mode(&f, 0o4751).expect("set the mode");
        assert_eq!(mode_of(&f).expect("read the mode"), 0o4751);
        set_mode(&f, 0o644).expect("set the mode");
        assert_eq!(mode_of(&f).expect("read the mode"), 0o644);
    }

    #[test]
    fn wx24_read_only_fixture_refuses_a_normal_user_write() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("ro");
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::write(dir.join("before"), b"1").expect("a write works before the fixture");
        let before = mode_of(&dir).expect("mode");
        {
            let _ro = ReadOnlyDir::new(&dir).expect("read-only");
            assert_eq!(
                mode_of(&dir).expect("mode"),
                0o555,
                "the setup changed access"
            );
            if rdy_store::pio::own_uid() != 0 {
                let err = std::fs::write(dir.join("after"), b"2").expect_err("refused");
                assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
                assert!(!dir.join("after").exists());
                assert!(std::fs::create_dir(dir.join("sub")).is_err());
            }
            assert_eq!(std::fs::read(dir.join("before")).expect("read"), b"1");
        }
        assert_eq!(mode_of(&dir).expect("mode"), before, "the old mode returns");
        std::fs::write(dir.join("after"), b"2").expect("a write works again");
        // hard links: one file, two names
        hard_link(&dir.join("after"), &dir.join("again")).expect("link");
        assert_eq!(link_count(&dir.join("after")).expect("count"), 2);
    }

    #[test]
    fn wx25a_a_process_group_ends_what_it_started() {
        let group = ProcessGroup::new().expect("group");
        // output: captured, and the member is reaped
        let out = group
            .output(&mut shell_script("echo hi; echo err >&2"))
            .expect("output");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
        assert!(group.leaders.lock().unwrap().is_empty());
        // a member that does not end by itself, and a child it starts in its group
        let mut cmd = shell_script("sleep 300 & echo $!; wait");
        cmd.stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = group.spawn(&mut cmd).expect("spawn");
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.take().expect("stdout")),
            &mut line,
        )
        .expect("the grandchild's pid");
        let grandchild: u32 = line.trim().parse().expect("a pid");
        assert!(process_running(grandchild));
        group.kill().expect("kill");
        child.wait().expect("reap");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !process_exited(grandchild) {
            assert!(Instant::now() < deadline, "the grandchild still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
        // a group with nothing left is stopped already
        group.kill().expect("kill again");
    }
}
