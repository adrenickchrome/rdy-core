//! The daemon: the accept loop, the per-connection hello and handshake, and stop.

use crate::ctl::{DaemonInfo, serve_ctl};
use crate::error::{E_DAEMON_START, E_DAEMON_VERSION, ErrorReply};
use crate::handler::Handler;
use crate::hello::{HelloReply, bad_build, read_hello, valid_build};
use crate::layout::{ProjectId, RunDir};
use crate::session::{Proto, SessionInfo, Sessions};
use crate::socket;
use crate::sys;
use rdy_store::fileid::FileId;
use rdy_store::layout::STORE_DIR;
use rdy_store::root_lock::RootLock;
use rdy_store::start_lock::{ExistingLock, StartGuard};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;

/// How long a detached daemon with no connections waits before exiting.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// How long `run` waits for connection tasks after a stop.
pub const STOP_GRACE: Duration = Duration::from_secs(5);
/// The least time between two `starting` replies on one connection.
pub const PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(200);

/// How often a daemon with no connections checks that its project's `.rdy` is still the one it
/// bound (final ruling: a daemon whose project is gone or replaced exits). The writer's idle tick.
pub const PROJECT_TICK: Duration = crate::writer::CHECKPOINT_TICK;

/// Read past a final reply at most this much before closing (see `close_after_reply`).
pub(crate) const DRAIN_AFTER_REPLY_BYTES: usize = 64 * 1024;

/// The pause between two tries at the start lock of a project that is gone (D-122E5).
const START_LOCK_RETRY: Duration = Duration::from_millis(2);

/// How long a bind waits for the project's root lock (D-BHHAH) when another process holds it: a
/// daemon of the project that is draining, or a writer that has not closed. The same bound as a
/// start's wait at the start lock (`serve::LOCKED_RETRY`).
const ROOT_LOCK_WAIT: Duration = Duration::from_secs(2);

/// The pause between two tries at the root lock.
const ROOT_LOCK_RETRY: Duration = Duration::from_millis(25);

/// What the end of a daemon's drain hands back to its caller, which lets it go once its store is
/// closed: the project's start lock, then the root lock (D-BHHAH). Dropping it frees both, the
/// start lock first.
#[must_use]
pub struct DrainHold {
    _start: Option<StartGuard>,
    _root: Option<RootLock>,
}

/// One daemon log line on stderr: `<unix ms> rdy serve: <text>`. A failed write (a full disk
/// under `daemon.log`, a closed stderr) loses the line, never the daemon.
pub(crate) fn log(text: &str) {
    if captured(text) {
        return;
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut sink = LOG_SINK.lock().unwrap_or_else(|e| e.into_inner());
    match sink.as_mut() {
        Some(f) => {
            let _ = writeln!(f, "{ms} rdy serve: {text}");
        }
        None => {
            let _ = writeln!(io::stderr().lock(), "{ms} rdy serve: {text}");
        }
    }
}

/// Where [`log`] writes instead of stderr while it is set: the run dir's `daemon.log` of a
/// daemon that serves inside a command's own process ([`crate::serve::serve_clone_history`]),
/// whose stderr is that command's.
static LOG_SINK: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// Sends every [`log`] line to `file` from now on, or back to stderr with `None`.
pub(crate) fn log_to(file: Option<std::fs::File>) {
    *LOG_SINK.lock().unwrap_or_else(|e| e.into_inner()) = file;
}

/// The live [`LogCapture`]s: each one's expected texts and the lines it took.
type Captures = Vec<(u64, Vec<String>, Vec<String>, Option<std::thread::ThreadId>)>;

static CAPTURES: Mutex<Captures> = Mutex::new(Vec::new());
/// How many [`LogCapture`]s are live, so a daemon with none never takes the lock.
static CAPTURING: AtomicUsize = AtomicUsize::new(0);

/// Whether a live capture expects `text` (it holds one of the capture's expected texts); it
/// then takes the line instead of stderr.
fn captured(text: &str) -> bool {
    if CAPTURING.load(Ordering::SeqCst) == 0 {
        return false;
    }
    let Ok(mut all) = CAPTURES.lock() else {
        return false;
    };
    let here = std::thread::current().id();
    for (_, expected, lines, only) in all.iter_mut() {
        if only.is_some_and(|t| t != here) {
            continue;
        }
        if expected.iter().any(|e| text.contains(e.as_str())) {
            lines.push(text.to_string());
            return true;
        }
    }
    false
}

/// Test hook: while the returned capture lives, a daemon log line (any thread) that holds one
/// of `expected` goes to it instead of stderr, so a test asserts the diagnostics it provokes
/// and every unexpected line stays visible.
#[doc(hidden)]
pub fn capture_log_for_tests(expected: &[&str]) -> LogCapture {
    capture(expected, None)
}

/// [`capture_log_for_tests`] for the lines the calling thread logs: a test whose expected text
/// can also come from another test's identical bind (the same derived port range) asserts only
/// its own.
#[doc(hidden)]
pub fn capture_thread_log_for_tests(expected: &[&str]) -> LogCapture {
    capture(expected, Some(std::thread::current().id()))
}

fn capture(expected: &[&str], only: Option<std::thread::ThreadId>) -> LogCapture {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    let expected = expected.iter().map(|e| e.to_string()).collect();
    CAPTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((id, expected, vec![], only));
    CAPTURING.fetch_add(1, Ordering::SeqCst);
    LogCapture { id }
}

/// The daemon log lines a test expects ([`capture_log_for_tests`]); dropping it ends the capture.
#[doc(hidden)]
pub struct LogCapture {
    id: u64,
}

impl LogCapture {
    /// The lines taken so far, in order, without their time prefix.
    pub fn lines(&self) -> Vec<String> {
        let all = CAPTURES.lock().unwrap_or_else(|e| e.into_inner());
        all.iter()
            .find(|(id, ..)| *id == self.id)
            .map(|(_, _, lines, _)| lines.clone())
            .unwrap_or_default()
    }
}

impl Drop for LogCapture {
    fn drop(&mut self) {
        let mut all = CAPTURES.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|(id, ..)| *id != self.id);
        CAPTURING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The peer went away mid-exchange (a client that closed or was killed before its reply): a
/// normal end of a connection, not an error to log.
fn is_hang_up(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    )
}

pub struct DaemonConfig {
    pub run: RunDir,
    pub version: String,
    /// This daemon's build id; `new` takes this binary's. A test may set another valid id.
    pub build: String,
    /// `None` never idles out (a foreground `rdy serve`).
    pub idle_timeout: Option<Duration>,
    /// Test hook: the peer account to accept instead of our own.
    #[doc(hidden)]
    pub expected_account: Option<sys::Account>,
    /// How long a daemon whose project is gone waits for the project's start lock before its
    /// socket goes (`serve.start_timeout`, D-122E5); `new` takes the default.
    pub start_timeout: Duration,
    /// Test hook: holds a daemon that a client of another version replaces between its decision
    /// to leave and its `exiting` reply.
    #[doc(hidden)]
    pub exiting_pause: Option<Arc<ExitingPause>>,
}

/// Test hook ([`DaemonConfig::exiting_pause`]): a daemon that a client of another version
/// replaces notifies `reached` once it has decided to leave, then waits for `release` before it
/// answers that client and stops. A test sends other hellos in that window.
#[doc(hidden)]
#[derive(Default)]
pub struct ExitingPause {
    pub reached: Notify,
    pub release: Notify,
}

impl DaemonConfig {
    pub fn new(run: RunDir, version: String) -> Self {
        DaemonConfig {
            run,
            version,
            build: crate::BUILD.to_string(),
            idle_timeout: None,
            expected_account: None,
            start_timeout: crate::client::DEFAULT_START_TIMEOUT,
            exiting_pause: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Starting(String),
    Ready,
}

/// The host's side of the `starting`/`ready` replies. Cheap to clone.
#[derive(Clone)]
pub struct Readiness(Arc<watch::Sender<Status>>);

impl Readiness {
    pub(crate) fn new() -> Self {
        Readiness(Arc::new(
            watch::channel(Status::Starting("starting".into())).0,
        ))
    }

    /// Sets the progress text sent in `starting` replies. Ignored once ready.
    pub fn progress(&self, text: &str) {
        self.0.send_if_modified(|s| match s {
            Status::Starting(p) if p != text => {
                *p = text.to_string();
                true
            }
            _ => false,
        });
    }

    /// From now on, hellos are answered `ready` and waiting ones are released.
    pub fn ready(&self) {
        self.0.send_replace(Status::Ready);
    }

    pub fn is_ready(&self) -> bool {
        matches!(*self.0.borrow(), Status::Ready)
    }

    fn subscribe(&self) -> watch::Receiver<Status> {
        self.0.subscribe()
    }
}

/// Why `run` returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// `DaemonHandle::stop` or the `stop` op.
    Stopped,
    /// No connections for the idle timeout.
    Idle,
    /// A client of another version arrived while no session was open.
    VersionReplaced,
    /// A client of the same version and another build arrived with no other connection, or the
    /// last connection closed after one came.
    BuildReplaced,
    /// The project's `.rdy` is gone or replaced (deleted, moved away, restored from a copy), or its
    /// store is (`project_parts`): the daemon serves nothing there and exits
    /// without writing to its store.
    ProjectGone,
}

impl ExitReason {
    fn label(self) -> &'static str {
        match self {
            ExitReason::Stopped => "stopped",
            ExitReason::Idle => "idle",
            ExitReason::VersionReplaced => "version replaced",
            ExitReason::BuildReplaced => "build replaced",
            ExitReason::ProjectGone => "project gone",
        }
    }
}

/// Controls a daemon from outside its `run`. Cheap to clone.
#[derive(Clone)]
pub struct DaemonHandle {
    info: DaemonInfo,
    run: RunDir,
    files: RunFiles,
    tick: Arc<Notify>,
    keepers: Keepers,
    check: Arc<ProjectCheck>,
    /// The daemon's idle timeout (`DaemonConfig::idle_timeout`).
    idle: Option<Duration>,
}

/// What keeps a daemon from idling out: its active clients (open socket connections, admitted MCP
/// over HTTP calls and open listens) plus its holds (a live page in view, ls6). `count` carries the
/// sum; every change of any part writes it under the watch's lock, so concurrent changes publish
/// their sums in order. That lock is the keepers' lock: admission, the build check, the last
/// client's end and the idle exit decide under it.
#[derive(Clone)]
struct Keepers {
    connections: Arc<AtomicUsize>,
    holds: Arc<AtomicUsize>,
    /// Admitted MCP over HTTP calls whose permits live ([`HttpPermit`]), and open listens.
    http_calls: Arc<AtomicUsize>,
    http_streams: Arc<AtomicUsize>,
    count: Arc<watch::Sender<usize>>,
    /// Whether a client of another build came (D-CCC6E): the daemon exits when its last active
    /// client ends. Read and written only inside `update`, under the watch's lock, as the active
    /// client count changes. Never cleared.
    replace: Arc<AtomicBool>,
    /// Whether the daemon is leaving to be replaced: its run files are gone or going. Under the
    /// same lock.
    leaving: Arc<AtomicBool>,
    /// The build of the client that latched the replacement: what W_DAEMON_BUILD names in this
    /// build's MCP over HTTP replies (HTTP carries no client build of its own). Set once.
    newer_build: Arc<OnceLock<String>>,
    /// The daemon's stop signal. Once it is set, admission is sealed.
    stop: Arc<watch::Sender<bool>>,
    reason: Arc<OnceLock<ExitReason>>,
    files: RunFiles,
    run: RunDir,
    /// Takes the start lock before this daemon's files go ([`ProjectCheck::leave`]).
    check: Arc<ProjectCheck>,
}

/// What a hello of another build, or any hello after one, finds under the keepers' lock.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BuildCheck {
    /// Serve this client.
    Serve,
    /// The daemon is leaving; this client hears `exiting`.
    Leaving,
    /// This client is alone with another build: the daemon leaves now.
    Replace,
}

impl Keepers {
    /// Applies `change` under the watch's lock and publishes the new sum.
    fn update(&self, change: impl FnOnce(&Self)) {
        self.count.send_modify(|n| {
            change(self);
            *n = self.active() + self.holds.load(Ordering::SeqCst);
        });
    }

    /// The active clients: open socket connections and admitted HTTP work. Read it under the lock.
    fn active(&self) -> usize {
        self.connections.load(Ordering::SeqCst) + self.http()
    }

    /// Admitted MCP over HTTP calls and open listens.
    fn http(&self) -> usize {
        self.http_calls.load(Ordering::SeqCst) + self.http_streams.load(Ordering::SeqCst)
    }

    fn counter(&self, work: HttpWork) -> &AtomicUsize {
        match work {
            HttpWork::Call => &self.http_calls,
            HttpWork::Listen => &self.http_streams,
        }
    }

    /// Inside `update`, after an active client ended: when it was the last one and a client of
    /// another build latched the replacement, marks the daemon leaving and removes its run files
    /// before a new client can be told anything (the next one starts a successor). True when the
    /// caller must then [`Self::leave_for_build`]. Holds and site pages are not active clients.
    fn leave_if_last(&self) -> bool {
        if self.active() == 0
            && self.replace.load(Ordering::SeqCst)
            && !self.leaving.swap(true, Ordering::SeqCst)
        {
            // under the keepers' lock: one try at the start lock, and no wait
            self.check.leave(false);
            return true;
        }
        false
    }

    /// Stops the daemon to be replaced, once [`Self::leave_if_last`] said so, outside the lock.
    fn leave_for_build(&self, why: &str) {
        log(why);
        let _ = self.reason.set(ExitReason::BuildReplaced);
        self.stop.send_replace(true);
    }

    /// The idle timer's end: under the lock, stops the daemon when nothing keeps it, so no request
    /// can enter between the check and the stop. True when it stopped the daemon.
    fn idle_exit(&self, idle: Duration) -> bool {
        let mut stopped = false;
        self.update(|k| {
            if k.active() + k.holds.load(Ordering::SeqCst) == 0 && !*k.stop.borrow() {
                let _ = k.reason.set(ExitReason::Idle);
                k.stop.send_replace(true);
                stopped = true;
            }
        });
        if stopped {
            log(&format!("idle for {} s, exiting", idle.as_secs_f64()));
        }
        stopped
    }

    /// Returns once no admitted HTTP work is left.
    async fn http_drained(&self) {
        let mut count = self.count.subscribe();
        loop {
            let busy = {
                let _sum = count.borrow_and_update();
                self.http()
            };
            if busy == 0 || count.changed().await.is_err() {
                return;
            }
        }
    }
}

/// While one lives, the daemon's idle timer does not run (ls6: a live page in view keeps the
/// daemon up; a page in a background tab closes its stream, ruling task-6). The project check
/// still runs on the idle tick, which counts socket connections only (D-A6ZZA). A hold is no
/// active client: it does not hold off a replacement by another build (D-CCC6E).
pub struct IdleHold(Keepers);

impl Drop for IdleHold {
    fn drop(&mut self) {
        self.0.update(|k| {
            k.holds.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// The kind of MCP over HTTP work a permit admits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpWork {
    /// One request: from its admission until its worker ends, even when its response is gone.
    Call,
    /// An open `subscriptions/listen` stream, until it ends.
    Listen,
}

/// The MCP over HTTP work a daemon runs now, for status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HttpActivity {
    /// Admitted calls whose permits live.
    pub calls: usize,
    /// Open listen streams.
    pub streams: usize,
}

/// MCP over HTTP's way into a daemon. Cheap to clone. Each admitted request holds an
/// [`HttpPermit`]: while one lives the daemon has an active client, as it has for an open socket
/// connection, so it neither idles out nor leaves to be replaced by another build (D-CCC6E). A
/// stop or a replacement seals admission, under the keepers' lock.
#[derive(Clone)]
pub struct HttpAdmission {
    keepers: Keepers,
}

impl HttpAdmission {
    /// Admits one piece of work, or `None` once the daemon is stopping or leaving to be replaced.
    pub fn admit(&self, work: HttpWork) -> Option<HttpPermit> {
        let mut admitted = false;
        self.keepers.update(|k| {
            if k.leaving.load(Ordering::SeqCst) || *k.stop.borrow() {
                return;
            }
            k.counter(work).fetch_add(1, Ordering::SeqCst);
            k.files.http_started();
            admitted = true;
        });
        admitted.then(|| HttpPermit {
            keepers: self.keepers.clone(),
            work,
        })
    }

    /// The project check of the daemon this admits into (see `DaemonHandle::check_project`):
    /// True when its project is gone or replaced. The writer's guard runs it when a write found
    /// the project's `.rdy` or store lost (D-BHHAH).
    pub fn check_project(&self) -> bool {
        self.keepers.check.check()
    }

    /// The calls and listens admitted now.
    pub fn activity(&self) -> HttpActivity {
        // under the watch's lock: one consistent pair
        let _sum = self.keepers.count.borrow();
        HttpActivity {
            calls: self.keepers.http_calls.load(Ordering::SeqCst),
            streams: self.keepers.http_streams.load(Ordering::SeqCst),
        }
    }

    /// The build of the client that latched this daemon's replacement while other clients were
    /// active, once one has: this build's next tool reply to each actor and run owes it
    /// W_DAEMON_BUILD. HTTP traffic never sets it.
    pub fn newer_build(&self) -> Option<String> {
        self.keepers.newer_build.get().cloned()
    }
}

/// One admitted piece of MCP over HTTP work ([`HttpAdmission::admit`]). Keep it with the worker,
/// not the response: a write runs on after its client goes away, and stays counted. Dropping the
/// last active client's permit after a client of another build came stops the daemon to be
/// replaced; during a stop, `daemon.pid` and the host's drain wait for it.
pub struct HttpPermit {
    keepers: Keepers,
    work: HttpWork,
}

impl HttpPermit {
    /// Completes once the daemon stops, after admission is sealed: an open stream ends then.
    pub async fn cancelled(&self) {
        let mut stop = self.keepers.stop.subscribe();
        let _ = stop.wait_for(|stopped| *stopped).await;
    }
}

impl Drop for HttpPermit {
    fn drop(&mut self) {
        let mut start = None;
        let mut last = false;
        self.keepers.update(|k| {
            k.counter(self.work).fetch_sub(1, Ordering::SeqCst);
            start = k.files.http_ended(&k.run);
            last = k.leave_if_last();
        });
        // last: no load or successor acts before every file of this daemon is gone
        drop(start);
        if last {
            self.keepers.leave_for_build(
                "the last MCP over HTTP request ended after a client of another build; exiting to be replaced",
            );
        }
    }
}

impl DaemonHandle {
    /// MCP over HTTP's admission into this daemon and its activity.
    pub fn http_admission(&self) -> HttpAdmission {
        HttpAdmission {
            keepers: self.keepers.clone(),
        }
    }

    /// Test hook: ends the idle timer now, as its expiry does: the daemon stops with `Idle` when
    /// no active client and no hold keeps it. True when it stopped. A daemon with no idle timeout
    /// never idles out. A test needs no clock.
    #[doc(hidden)]
    pub fn expire_idle(&self) -> bool {
        self.idle.is_some_and(|idle| self.keepers.idle_exit(idle))
    }

    /// Asks `run` to stop. Like every ordinary stop (this, the `stop` op, the idle timer, a client
    /// of another build or version) it takes the project's start lock before the socket record and
    /// the socket go, and the daemon keeps the lock until the host's drain ends
    /// ([`Self::drained`]; D-122E5), so no load places a store and no successor opens one while a
    /// write is in flight. It waits for the lock up to the start timeout. When another holder
    /// keeps the lock that long, the record, the socket and the pid file stay until the drain
    /// instead. Either way the socket is out of reach of new clients once this returns, and `run`
    /// then leaves those paths alone (a successor may already have re-created them); `run` drains
    /// and returns. While admitted MCP over HTTP work runs, the pid file stays until its last
    /// permit ends. The stop seals HTTP admission. A second stop is a no-op.
    pub fn stop(&self) {
        // before the signal, so `run` cannot get to the files first and this return before
        // the lock is held
        self.check.leave(true);
        self.info
            .stop
            .send_if_modified(|s| !std::mem::replace(s, true));
    }

    pub fn sessions(&self) -> Sessions {
        self.info.sessions.clone()
    }

    /// Open connections, from accept to close, whether or not past their hello.
    pub fn connections(&self) -> usize {
        self.info.connections.load(Ordering::SeqCst)
    }

    /// The socket this daemon bound.
    pub fn socket(&self) -> PathBuf {
        self.files.socket(&self.run)
    }

    /// Test hook: runs the idle tick's project check now (it runs every `PROJECT_TICK` while no
    /// connection is open), so a test needs no sleep.
    #[doc(hidden)]
    pub fn tick(&self) {
        self.tick.notify_one();
    }

    /// Holds the daemon up: the idle timer does not run while the hold lives.
    pub fn hold(&self) -> IdleHold {
        self.keepers.update(|k| {
            k.holds.fetch_add(1, Ordering::SeqCst);
        });
        IdleHold(self.keepers.clone())
    }

    /// Active clients (open socket connections, admitted MCP over HTTP work) plus holds: while
    /// above 0, the daemon does not idle out.
    pub fn keepers(&self) -> usize {
        *self.keepers.count.borrow()
    }

    /// [`Self::keepers`] as a watch.
    pub fn keepers_watch(&self) -> watch::Receiver<usize> {
        self.keepers.count.subscribe()
    }

    /// Turns true when the daemon stops, for any reason.
    pub fn stopped(&self) -> watch::Receiver<bool> {
        self.info.stop.subscribe()
    }

    /// The project check (D-A6ZZA) that a hello runs: when the project's `.rdy` or another of its
    /// parts (`project_parts`) is gone or replaced, removes this daemon's socket record and socket
    /// that still name it and stops the daemon with `ProjectGone`; `daemon.pid` stays until
    /// [`Self::drained`]. True when the project is gone. False before the bind.
    pub fn check_project(&self) -> bool {
        self.check.check()
    }

    /// [`Self::check_project`] for async callers: the check, which may wait at the start lock,
    /// runs on the blocking pool, so a runtime worker never sleeps in it.
    pub async fn check_project_async(&self) -> bool {
        self.check.check_async().await
    }

    /// The host's word that the daemon's last write has ended. A daemon that stops leaves some run
    /// state in place when `run` returns, because a host may still finish writes on the blocking
    /// pool (D-122E5): `daemon.pid` (p-3MJBQ), and the project's start lock or, when the stop
    /// could not take it, the listener, the socket and its record. This removes each file while
    /// it is still this daemon's, closes the listener, and then lets the start lock go. A project
    /// with no start lock to take (it is being deleted) has had every file removed already, and
    /// then this does nothing. While admitted MCP over HTTP work runs, all of this waits for its
    /// last permit to end.
    pub fn drained(&self) {
        let mut files = self.files.lock();
        let held = files.drained(&self.run);
        drop(files);
        // last: no load or successor acts before every file of this daemon is gone
        drop(held);
    }

    /// A start that fails once its endpoint is bound and recorded, before `run`, while this
    /// process still holds the project's start lock (`start`). An ordinary stop would wait for
    /// that lock, which this process holds, and keep every file until a drain that never comes.
    /// This stop takes the held lock instead: the record and the endpoint go under it, then the
    /// pid file. It hands the locks back (the start lock and the root lock), for the caller to let
    /// go once its store is closed.
    #[must_use]
    pub fn stop_failed_start(&self, start: StartGuard) -> Option<DrainHold> {
        self.files.remove_endpoint_under(start, &self.run);
        self.stop();
        self.files.lock().drained(&self.run)
    }
}

pub struct Daemon {
    config: DaemonConfig,
    handler: Arc<dyn Handler>,
    info: DaemonInfo,
    readiness: Readiness,
    /// Set by the path that stops the daemon for a reason other than `Stopped`.
    reason: Arc<OnceLock<ExitReason>>,
    /// The active clients plus the holds, so `run` can watch the sum reach 0 (the idle timer).
    keepers: Keepers,
    files: RunFiles,
    listener: Option<sys::Listener>,
    /// The project check; it holds the identity of the project's `.rdy` and of its other parts
    /// from the bind on, and hellos from another project are refused.
    check: Arc<ProjectCheck>,
    /// `DaemonHandle::tick`: an idle tick now.
    tick: Arc<Notify>,
}

impl Daemon {
    pub fn new(config: DaemonConfig, handler: Arc<dyn Handler>) -> Daemon {
        let info = DaemonInfo {
            pid: std::process::id(),
            version: config.version.clone(),
            build: config.build.clone(),
            started_at: Instant::now(),
            sessions: Sessions::default(),
            connections: Arc::new(AtomicUsize::new(0)),
            stop: Arc::new(watch::channel(false).0),
        };
        let reason = Arc::new(OnceLock::new());
        let files = RunFiles::default();
        let check = Arc::new(ProjectCheck {
            root: config.run.root(),
            project: OnceLock::new(),
            parts: OnceLock::new(),
            reason: Arc::clone(&reason),
            run: config.run.clone(),
            files: files.clone(),
            stop: Arc::clone(&info.stop),
            start_timeout: config.start_timeout,
            leaving: Mutex::new(false),
            entered: Mutex::new(None),
        });
        let keepers = Keepers {
            connections: Arc::clone(&info.connections),
            holds: Arc::new(AtomicUsize::new(0)),
            http_calls: Arc::new(AtomicUsize::new(0)),
            http_streams: Arc::new(AtomicUsize::new(0)),
            count: Arc::new(watch::channel(0).0),
            replace: Arc::new(AtomicBool::new(false)),
            leaving: Arc::new(AtomicBool::new(false)),
            newer_build: Arc::new(OnceLock::new()),
            stop: Arc::clone(&info.stop),
            reason: Arc::clone(&reason),
            files: files.clone(),
            run: config.run.clone(),
            check: Arc::clone(&check),
        };
        Daemon {
            config,
            handler,
            info,
            readiness: Readiness::new(),
            reason,
            keepers,
            files,
            listener: None,
            check,
            tick: Arc::new(Notify::new()),
        }
    }

    pub fn readiness(&self) -> Readiness {
        self.readiness.clone()
    }

    pub fn handle(&self) -> DaemonHandle {
        DaemonHandle {
            info: self.info.clone(),
            run: self.config.run.clone(),
            files: self.files.clone(),
            tick: Arc::clone(&self.tick),
            keepers: self.keepers.clone(),
            check: Arc::clone(&self.check),
            idle: self.config.idle_timeout,
        }
    }

    /// Takes the project's root lock (D-BHHAH), waiting up to [`ROOT_LOCK_WAIT`] for another
    /// process that holds it. Held by another process after that, the bind fails and makes
    /// nothing.
    async fn take_root_lock(&self) -> io::Result<RootLock> {
        let root = self.config.run.root();
        let until = tokio::time::Instant::now() + ROOT_LOCK_WAIT;
        loop {
            match RootLock::try_take(&root) {
                Ok(Some(lock)) => return Ok(lock),
                Ok(None) if tokio::time::Instant::now() < until => {
                    tokio::time::sleep(ROOT_LOCK_RETRY).await;
                }
                Ok(None) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!(
                            "could not start the daemon: the root lock of {} is held by another process, a daemon or a writer of this project that has not ended",
                            root.display()
                        ),
                    ));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Binds the socket, writes the pid file and records the socket (`socket::bind`). Call only
    /// while holding the store lock.
    pub async fn bind(&mut self) -> io::Result<()> {
        // D-BHHAH: the root lock first, so a project whose old writer lives (its `.rdy` removed
        // or replaced, its drain not over) gets no new daemon, and nothing is made for it. It is
        // held until the host's drain ends (`DaemonHandle::drained`).
        let root = self.take_root_lock().await?;
        let (listener, path, project) = socket::bind(&self.config.run).await?;
        self.files.bound(path, project);
        self.files.lock().root = Some(root);
        let _ = self.check.project.set(project);
        let _ = self
            .check
            .parts
            .set(project_parts(&self.check.root.join(".rdy")));
        self.listener = Some(listener);
        Ok(())
    }

    /// Serves connections until stopped, idle for `idle_timeout`, or replaced by another
    /// version. Then, in order: takes the start lock and removes the socket record and the socket
    /// (unless a stop already did), stops accepting and drops the listener, tells every
    /// connection to finish, and waits for them up to `STOP_GRACE`. After any stop the pid file
    /// stays, with the start lock the stop took or, when it took none, with the listener, the
    /// socket and its record (D-122E5): the host ends them with `DaemonHandle::drained` once its
    /// last write has ended. Every connection and listener this dropped is closed once it
    /// returns, so on Windows no instance of its own keeps the pipe's name
    /// (`sys::dropped_ends_closed`).
    pub async fn run(mut self) -> io::Result<ExitReason> {
        let (mut listener, project) = self
            .listener
            .take()
            .zip(self.check.project.get().copied())
            .ok_or_else(|| io::Error::other("run before bind"))?;
        log(&format!(
            "listening on {}",
            self.files.socket(&self.config.run).display()
        ));
        let ctx = Arc::new(Conn {
            version: self.config.version.clone(),
            build: self.config.build.clone(),
            expected_account: match self.config.expected_account {
                Some(account) => account,
                None => sys::own_account()?,
            },
            handler: Arc::clone(&self.handler),
            info: self.info.clone(),
            readiness: self.readiness.clone(),
            reason: Arc::clone(&self.reason),
            run: self.config.run.clone(),
            files: self.files.clone(),
            project,
            root: self.config.run.root(),
            check: Arc::clone(&self.check),
            keepers: self.keepers.clone(),
            exiting_pause: self.config.exiting_pause.clone(),
        });
        let idle = self.config.idle_timeout;
        let mut stop = self.info.stop.subscribe();
        let mut count = self.keepers.count.subscribe();
        // armed at the start when nothing keeps the daemon (a hold taken before this subscribe
        // is never seen as a change), and on each drop of the count to 0
        let mut idle_at = if *count.borrow_and_update() == 0 {
            idle.map(|t| tokio::time::Instant::now() + t)
        } else {
            None
        };
        // the project check while no connection is open (a connection checks at its hello)
        let mut project_tick = tokio::time::interval(PROJECT_TICK);
        project_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let tick = Arc::clone(&self.tick);
        let mut tasks = JoinSet::new();
        loop {
            if *stop.borrow_and_update() {
                break;
            }
            while tasks.try_join_next().is_some() {}
            let idle_now = self.info.connections.load(Ordering::SeqCst) == 0;
            tokio::select! {
                _ = stop.changed() => {}
                _ = project_tick.tick(), if idle_now => {
                    ctx.check_project().await;
                }
                _ = tick.notified() => {
                    if self.info.connections.load(Ordering::SeqCst) == 0 {
                        ctx.check_project().await;
                    }
                }
                // the sender lives in `self`, so this never errors
                _ = count.changed() => {
                    idle_at = if *count.borrow_and_update() == 0 {
                        idle.map(|t| tokio::time::Instant::now() + t)
                    } else {
                        None
                    };
                }
                // under the keepers' lock: an HTTP request admitted meanwhile keeps the daemon,
                // and its count change arms the timer again when it ends
                _ = sleep_until_some(idle_at), if idle_at.is_some() => {
                    idle_at = None;
                    self.keepers.idle_exit(idle.unwrap_or_default());
                }
                accepted = listener.accept() => match accepted {
                    Ok(stream) => {
                        self.keepers.update(|k| {
                            k.connections.fetch_add(1, Ordering::SeqCst);
                        });
                        idle_at = None;
                        let end = ConnEnd {
                            sessions: self.info.sessions.clone(),
                            keepers: self.keepers.clone(),
                            handler: Arc::clone(&self.handler),
                            session: None,
                        };
                        tasks.spawn(Arc::clone(&ctx).serve(stream, end));
                    }
                    Err(e) => {
                        log(&format!("accept failed: {e}"));
                        // e.g. out of fds: don't spin
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
            }
        }
        let reason = self.reason.get().copied().unwrap_or(ExitReason::Stopped);
        // (1) the start lock, then the socket record and the socket, unless a stop took them
        // already (D-122E5). The lock may wait for another holder, on the blocking pool; the
        // listener stays open until the files are settled
        let check = Arc::clone(&self.check);
        if let Err(e) = tokio::task::spawn_blocking(move || check.leave(true)).await {
            log(&format!("the stop's start lock step failed: {e}"));
        }
        // (2) stop accepting. A daemon that keeps its socket through its drain keeps the
        // listener with it, still taking clients, so a load still finds a live peer there. The
        // pid file stays for the host (`DaemonHandle::drained`)
        self.files.close_listener(listener);
        self.files.remove_endpoint(&self.config.run);
        // (3) every connection task sees `info.stop` and finishes; admission is sealed (the stop
        // is set), so every open listen hears its cancel, and an admitted call runs to its end
        while tasks.try_join_next().is_some() {}
        if reason != ExitReason::Idle {
            log(&format!(
                "stop requested, draining {} connections",
                tasks.len()
            ));
        }
        let http = self.keepers.http();
        if http > 0 {
            log(&format!(
                "stop requested, draining {http} MCP over HTTP requests"
            ));
        }
        // (4) the bounded wait, for connections and admitted HTTP work alike
        let keepers = self.keepers.clone();
        let drained = tokio::time::timeout(STOP_GRACE, async {
            while tasks.join_next().await.is_some() {}
            keepers.http_drained().await;
        })
        .await;
        if drained.is_err() {
            log(&format!(
                "{} connections still open after {} s; abandoning them",
                tasks.len(),
                STOP_GRACE.as_secs()
            ));
            let http = self.keepers.http();
            if http > 0 {
                log(&format!(
                    "{http} MCP over HTTP requests still running after {} s; daemon.pid stays until they end",
                    STOP_GRACE.as_secs()
                ));
            }
        }
        // abort what is left and wait until each task is gone, its connection with it; each
        // task's `ConnEnd` still runs. A handler inside `spawn_blocking` finishes on its own
        // thread and its reply goes nowhere.
        tasks.shutdown().await;
        // (5) the listener (unless kept) and the connections are dropped: wait for their close
        if let Err(e) = sys::dropped_ends_closed(&self.files.socket(&self.config.run)).await {
            log(&format!("could not wait for the connections to close: {e}"));
        }
        log(&format!("exiting ({})", reason.label()));
        Ok(reason)
    }
}

/// Sleeps until `at`; never completes for `None` (the caller guards the branch anyway).
async fn sleep_until_some(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The removal of this daemon's socket record, endpoint and pid file, done exactly once by
/// whichever stop path gets there first. Each goes only while it is still this daemon's: the paths
/// may belong to a successor, or to the project that replaced this one (final ruling). The record
/// goes only while it names this daemon's endpoint and project, the pid file only while it names
/// this process, and the endpoint only while it is the one this daemon bound. The lock is held
/// across the removal, so every caller returns only once the files are gone. The endpoint is the
/// one `bind` bound, so a project renamed or deleted while the daemon runs still has its socket
/// removed. Before a bind nothing is this daemon's.
///
/// The record and the endpoint can go before the pid file (`remove_endpoint`): a daemon that
/// stops takes no new client, and keeps `daemon.pid` until its writes in flight have drained,
/// since a client keeps waiting while that file names a live process (p-3MJBQ).
///
/// D-122E5: every stop (the project check, `DaemonHandle::stop`, the `stop` op, the idle timer, a
/// client of another build or version; [`ProjectCheck::leave`]) takes the project's start lock
/// before the record and the endpoint go, and it is held here until the drain ends
/// ([`DaemonHandle::drained`]), so no load places a store and no successor opens one while this
/// daemon's writes drain. A stop that cannot take the lock keeps the record, the endpoint, the
/// listener and the pid file until then instead, so a load finds a live peer and is refused.
///
/// Admitted MCP over HTTP work ([`HttpPermit`]) is writes in flight on every stop path, whatever
/// the start lock: while a permit lives, `daemon.pid` stays, and the host's drain waits too. The
/// last permit's end finishes what came meanwhile.
#[derive(Clone, Default)]
struct RunFiles(Arc<Mutex<Files>>);

#[derive(Default)]
struct Files {
    /// The record and the endpoint are removed, or were not this daemon's when the first
    /// removal came.
    endpoint_removed: bool,
    /// The same for the pid file.
    pid_removed: bool,
    bound: Option<Bound>,
    /// The project's start lock, taken by the project check before the endpoint went.
    start: Option<StartGuard>,
    /// The project's root lock (D-BHHAH), taken by the bind and held until the drain ends: it
    /// lives outside `.rdy`, so it holds when `.rdy` was removed or replaced.
    root: Option<RootLock>,
    /// The project check could not take the start lock: every file stays until the drain ends.
    kept: bool,
    /// The listener, still taking clients while `kept`.
    listener: Option<sys::KeptListener>,
    /// Live HTTP permits, counted with the keepers under their lock.
    http_live: usize,
    /// The pid file's removal came while `http_live` was above 0: it goes with the last permit.
    pid_held: bool,
    /// The host's drain came while `http_live` was above 0: it ends with the last permit.
    drain_pending: bool,
}

impl Files {
    fn remove_endpoint(&mut self, run: &RunDir) {
        if self.kept || std::mem::replace(&mut self.endpoint_removed, true) {
            return;
        }
        let Some(bound) = &self.bound else {
            return;
        };
        // the record first: no client follows it to a socket that is going away
        if run.record_names(&bound.socket, bound.project) {
            remove_if_present(&run.socket_record());
        }
        if bound.socket_id.is_some() && sys::endpoint_identity(&bound.socket) == bound.socket_id {
            remove_if_present(&bound.socket);
        }
    }

    /// A stop has taken this daemon's files: the start lock is held, they are kept until the
    /// drain, or the record and the endpoint went already.
    fn ended(&self) -> bool {
        self.start.is_some() || self.kept || self.endpoint_removed
    }

    fn remove_pid(&mut self, run: &RunDir) {
        if self.kept || self.pid_removed {
            return;
        }
        if self.http_live > 0 {
            self.pid_held = true;
            return;
        }
        self.pid_removed = true;
        if self.bound.is_none() {
            return;
        }
        let own = sys::own_pid_record().ok();
        let own = own.as_deref().and_then(sys::parse_pid_record);
        if own.is_some() && run.pid_record() == own {
            remove_if_present(&run.pid_file());
        }
    }

    /// The end of the drain: closes a kept listener, removes every file still to go, and hands
    /// back the start lock and the root lock for the caller to let go once this lock is
    /// released.
    fn drained(&mut self, run: &RunDir) -> Option<DrainHold> {
        if self.http_live > 0 {
            self.drain_pending = true;
            return None;
        }
        // closed first: a client that connects now finds no live peer, and goes to the lock
        drop(self.listener.take());
        self.kept = false;
        self.remove_endpoint(run);
        self.remove_pid(run);
        let (start, root) = (self.start.take(), self.root.take());
        (start.is_some() || root.is_some()).then_some(DrainHold {
            _start: start,
            _root: root,
        })
    }

    /// One HTTP permit ended. The last one finishes a drain or a pid file removal that came
    /// meanwhile, and hands back the locks as `drained` does.
    fn http_ended(&mut self, run: &RunDir) -> Option<DrainHold> {
        self.http_live = self.http_live.saturating_sub(1);
        if self.http_live > 0 {
            return None;
        }
        if std::mem::take(&mut self.drain_pending) {
            return self.drained(run);
        }
        if std::mem::take(&mut self.pid_held) {
            self.remove_pid(run);
        }
        None
    }
}

/// What a bind made.
struct Bound {
    socket: PathBuf,
    /// What tells the endpoint from a later one at its path (`sys::endpoint_identity`).
    socket_id: Option<FileId>,
    project: ProjectId,
}

impl RunFiles {
    fn lock(&self) -> std::sync::MutexGuard<'_, Files> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn bound(&self, socket: PathBuf, project: ProjectId) {
        self.lock().bound = Some(Bound {
            socket_id: sys::endpoint_identity(&socket),
            socket,
            project,
        });
    }

    fn socket(&self, run: &RunDir) -> PathBuf {
        self.lock()
            .bound
            .as_ref()
            .map_or_else(|| run.socket(), |b| b.socket.clone())
    }

    /// The record, the endpoint and the pid file, whichever are still to go.
    fn remove(&self, run: &RunDir) {
        let mut files = self.lock();
        files.remove_endpoint(run);
        files.remove_pid(run);
    }

    /// The record and the endpoint only; the pid file stays (see the type).
    fn remove_endpoint(&self, run: &RunDir) {
        self.lock().remove_endpoint(run);
    }

    /// See [`Files::ended`].
    fn ended(&self) -> bool {
        self.lock().ended()
    }

    /// The project check took the start lock: the record and the endpoint go now, under it, and
    /// it is held until the drain ends.
    fn remove_endpoint_under(&self, start: StartGuard, run: &RunDir) {
        let mut files = self.lock();
        files.start = Some(start);
        files.remove_endpoint(run);
    }

    /// The project check could not take the start lock: every file stays until the drain ends.
    fn keep_until_drained(&self) {
        self.lock().kept = true;
    }

    /// An HTTP permit was admitted (under the keepers' lock).
    fn http_started(&self) {
        self.lock().http_live += 1;
    }

    /// An HTTP permit ended (under the keepers' lock); see `Files::http_ended`.
    fn http_ended(&self, run: &RunDir) -> Option<DrainHold> {
        self.lock().http_ended(run)
    }

    /// Closes the listener, or keeps it taking clients until the drain ends while the files are
    /// kept.
    fn close_listener(&self, listener: sys::Listener) {
        let mut files = self.lock();
        if files.kept {
            files.listener = Some(listener.keep());
        }
    }
}

fn remove_if_present(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != io::ErrorKind::NotFound
    {
        log(&format!("could not remove {}: {e}", path.display()));
    }
}

/// What every connection task shares.
struct Conn {
    version: String,
    build: String,
    expected_account: sys::Account,
    handler: Arc<dyn Handler>,
    info: DaemonInfo,
    readiness: Readiness,
    reason: Arc<OnceLock<ExitReason>>,
    run: RunDir,
    files: RunFiles,
    /// The project this daemon serves (its `.rdy` at the bind) and its canonical root.
    project: ProjectId,
    root: PathBuf,
    check: Arc<ProjectCheck>,
    keepers: Keepers,
    exiting_pause: Option<Arc<ExitingPause>>,
}

/// The project check (final ruling, D-A6ZZA), shared by every socket connection, the idle tick
/// and every `DaemonHandle` (the site runs it at each accepted HTTP connection, ls6).
/// What the project check watches beside `.rdy`, with its identity now: the store's directory and
/// its lock file, each if it stands. On every platform a delete can stop part way or leave
/// directories behind (D-6JZ5V), so `.rdy` may stand with no store in it, and a daemon would run
/// on with nothing to serve. The daemon holds the store's lock, and only its own end changes these
/// two. It is read once, at the bind; the check adds no timer.
fn project_parts(rdy_dir: &Path) -> Vec<(PathBuf, FileId)> {
    let store = rdy_dir.join(STORE_DIR);
    [store.join("lock"), store]
        .into_iter()
        .filter_map(|path| FileId::lstat(&path).ok().map(|id| (path, id)))
        .collect()
}

/// Why [`ProjectCheck::take_start`] has no start lock to hand over.
enum NoStart {
    /// No lock stands in the project, which is being deleted or taken apart; none is made.
    Absent,
    /// Another holder keeps it past the wait, or it cannot be taken at all.
    Failed(String),
}

impl std::fmt::Display for NoStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoStart::Absent => f.write_str("the project is being deleted"),
            NoStart::Failed(why) => f.write_str(why),
        }
    }
}

struct ProjectCheck {
    /// The canonical project root.
    root: PathBuf,
    /// The identity of the project's `.rdy` at the bind; unset before it.
    project: OnceLock<ProjectId>,
    /// What else stands for the project, with its identity at the bind (`project_parts`).
    parts: OnceLock<Vec<(PathBuf, FileId)>>,
    reason: Arc<OnceLock<ExitReason>>,
    run: RunDir,
    files: RunFiles,
    stop: Arc<watch::Sender<bool>>,
    /// How long it waits for the start lock (`DaemonConfig::start_timeout`).
    start_timeout: Duration,
    /// Set once the project is found gone. Every other caller waits here while the first one
    /// takes the start lock, and then has the same answer.
    leaving: Mutex<bool>,
    /// Test hook: told each time the check starts to wait for a start lock another holder keeps.
    entered: Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>,
}

impl ProjectCheck {
    /// [`Self::check`] on the blocking pool: its wait at the start lock never holds a runtime
    /// worker. A panic in the check goes on to the caller.
    async fn check_async(self: &Arc<Self>) -> bool {
        let this = Arc::clone(self);
        match tokio::task::spawn_blocking(move || this.check()).await {
            Ok(gone) => gone,
            Err(e) => match e.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(_) => false,
            },
        }
    }

    /// Whether `<root>/.rdy` (from `lstat`) is no longer `project`, the `.rdy` this daemon bound
    /// with: gone, or another directory (a restore, a copy moved into place). The same for each of
    /// the project's other parts.
    fn gone(&self, project: ProjectId) -> bool {
        let changed = |path: &Path, bound: FileId| match FileId::lstat(path) {
            Ok(id) => id != bound,
            Err(_) => true,
        };
        changed(&self.root.join(".rdy"), project)
            || self
                .parts
                .get()
                .is_some_and(|parts| parts.iter().any(|(path, id)| changed(path, *id)))
    }

    /// When the project is gone, takes the project's start lock (D-122E5), removes this daemon's
    /// socket record and endpoint while they still name it (`RunFiles::remove_endpoint_under`),
    /// then stops with `ProjectGone`. The lock and `daemon.pid` stay until the host's writes in
    /// flight have drained (`DaemonHandle::drained`). When the lock cannot be had within the start
    /// timeout, or no lock stands in a project being deleted, every file stays until then
    /// (`RunFiles::keep_until_drained`). True when the project is gone; false before the bind.
    fn check(&self) -> bool {
        let Some(project) = self.project.get().copied() else {
            return false;
        };
        let mut leaving = self.leaving.lock().unwrap_or_else(|e| e.into_inner());
        if *leaving {
            return true;
        }
        if !self.gone(project) {
            return false;
        }
        *leaving = true;
        if self.reason.set(ExitReason::ProjectGone).is_ok() {
            log(&format!(
                "the project's .rdy at {} is gone or replaced; exiting",
                self.root.display()
            ));
        }
        // before any reply: a client's retry may start a successor at once, and waits at the lock.
        // An ordinary stop that came first has the lock or the files already (`Self::leave`)
        if !self.files.ended() {
            match self.take_start(project, self.start_timeout) {
                Ok(start) => self.files.remove_endpoint_under(start, &self.run),
                Err(why) => {
                    log(&format!(
                        "could not lock {} ({why}); the socket stays until the writes in flight end",
                        self.run.start_lock().display()
                    ));
                    self.files.keep_until_drained();
                }
            }
        }
        self.stop.send_replace(true);
        true
    }

    /// The files' side of an ordinary stop (`DaemonHandle::stop`, the `stop` op, the idle timer, a
    /// client of another build or version), the project check's rule for a project that is gone
    /// (D-122E5): takes the project's start lock before the socket record and the socket go, and
    /// keeps it until the host's drain ends (`DaemonHandle::drained`), so no load places a store
    /// and no successor opens one while a write is in flight. `wait` tries the lock until the
    /// start timeout; without it the lock is tried once, for a caller under the keepers' lock. A
    /// lock that cannot be had keeps the record, the socket and the pid file until the drain. A
    /// project with no start lock standing (it is being deleted) has nothing to hold: every file
    /// goes now. Nothing happens when a stop or the project check took the files already, or,
    /// without `wait`, while the project check is waiting for the lock itself: it removes them.
    fn leave(&self, wait: bool) {
        let _leaving = if wait {
            self.leaving.lock().unwrap_or_else(|e| e.into_inner())
        } else {
            match self.leaving.try_lock() {
                Ok(leaving) => leaving,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return,
            }
        };
        let Some(project) = self.project.get().copied() else {
            self.files.remove(&self.run);
            return;
        };
        if self.files.ended() {
            return;
        }
        let timeout = if wait {
            self.start_timeout
        } else {
            Duration::ZERO
        };
        match self.take_start(project, timeout) {
            Ok(start) => self.files.remove_endpoint_under(start, &self.run),
            Err(NoStart::Absent) => self.files.remove(&self.run),
            Err(NoStart::Failed(why)) => {
                log(&format!(
                    "could not lock {} ({why}); the socket stays until the writes in flight end",
                    self.run.start_lock().display()
                ));
                self.files.keep_until_drained();
            }
        }
    }

    /// The start lock of the `.rdy` that stands at the project's root now, which a load or a
    /// successor would take, tried until the start timeout. Why not, when another holder keeps it
    /// that long or it cannot be taken at all (no `.rdy` stands).
    ///
    /// While the `.rdy` this daemon bound with (`project`) still stands, its store or run state
    /// went: the project is being deleted or taken apart. Its start lock is then taken only where
    /// it stands, and nothing is made in the project, so a delete finishes (df3). With no lock
    /// left there it cannot be taken, as with no `.rdy`. A `.rdy` that replaced it gets its lock
    /// made, as a load or a successor would make it.
    fn take_start(&self, project: ProjectId, wait: Duration) -> Result<StartGuard, NoStart> {
        let rdy_dir = self.run.rdy_dir();
        let same = FileId::lstat(rdy_dir).is_ok_and(|id| id == project);
        let until = Instant::now() + wait;
        loop {
            let taken = if same {
                match StartGuard::try_take_existing(rdy_dir) {
                    Ok(ExistingLock::Held(start)) => Ok(Some(start)),
                    Ok(ExistingLock::Busy) => Ok(None),
                    Ok(ExistingLock::Absent) => return Err(NoStart::Absent),
                    Err(e) => Err(e),
                }
            } else {
                StartGuard::try_take(rdy_dir)
            };
            match taken {
                Ok(Some(start)) => return Ok(start),
                Ok(None) if Instant::now() < until => {
                    if let Some(tx) = self.entered.lock().unwrap().as_ref() {
                        let _ = tx.send(());
                    }
                    std::thread::sleep(START_LOCK_RETRY)
                }
                Ok(None) => {
                    return Err(NoStart::Failed(format!(
                        "held for {} s by another process",
                        wait.as_secs()
                    )));
                }
                Err(e) => return Err(NoStart::Failed(e.to_string())),
            }
        }
    }
}

/// The refusal of a hello from another project: the daemon on `socket` serves the project at
/// `root` as process `pid` (ruling task-3-round1; the final ruling names the process). A daemon
/// whose own project is gone or replaced is `stopping`: its error says so and carries
/// `stopping: true`, and the client retries once, which starts the project's own daemon.
/// Otherwise the client's own daemon is not running.
fn another_project(socket: &Path, root: &Path, pid: u32, stopping: bool) -> ErrorReply {
    // D-EDS38: the root as a person reads it; identity and I/O keep the canonical path
    let message = format!(
        "the daemon on {} serves another project ({}, process {pid})",
        socket.display(),
        rdy_store::pio::display_path(root)
    );
    if !stopping {
        return ErrorReply::new(
            E_DAEMON_START,
            message,
            "this project's daemon is not running; run rdy serve here, or remove a stale .rdy/run/daemon.sock copied from another project",
        );
    }
    let mut e = ErrorReply::new(
        E_DAEMON_START,
        message,
        format!(
            "that daemon is stopping; run the command again. If it keeps answering, end process {pid}"
        ),
    );
    e.extra.insert("stopping".into(), true.into());
    e
}

/// The end of a connection, run on every way out of its task (return, panic, abort): removes
/// the session if one was opened, calls `session_ended` once, and uncounts the connection.
struct ConnEnd {
    sessions: Sessions,
    keepers: Keepers,
    handler: Arc<dyn Handler>,
    session: Option<SessionInfo>,
}

impl Drop for ConnEnd {
    fn drop(&mut self) {
        if let Some(s) = self.session.take() {
            self.sessions.remove(s.id);
            let handler = Arc::clone(&self.handler);
            // a panicking hook must not abort the process from inside a drop
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler.session_ended(&s)))
                .is_err()
            {
                log(&format!("session_ended panicked for session {}", s.id));
            }
        }
        // under the watch's lock, so concurrent ends publish their counts in order; the sum
        // keeps the holds. The last active client of a latched daemon stops it: admitted HTTP
        // work is active, holds and site pages are not (D-CCC6E)
        let mut last = false;
        self.keepers.update(|k| {
            k.connections.fetch_sub(1, Ordering::SeqCst);
            last = k.leave_if_last();
        });
        if last {
            self.keepers.leave_for_build(
                "the last connection closed after a client of another build; exiting to be replaced",
            );
        }
    }
}

/// Aborts a spawned task when dropped, so an abandoned connection takes its MCP session along.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn write_reply<W: AsyncWrite + Unpin>(w: &mut W, reply: &HelloReply) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(reply).map_err(io::Error::other)?;
    bytes.push(b'\n');
    w.write_all(&bytes).await?;
    w.flush().await
}

/// Writes a final reply and closes. Bytes the client already sent are read off first: closing a
/// Unix socket with unread input makes Linux report ECONNRESET to the peer, which could hide the
/// reply it is about to read.
async fn close_after_reply(mut stream: sys::Stream, reply: &HelloReply) {
    if write_reply(&mut stream, reply).await.is_err() {
        return;
    }
    let _ = stream.shutdown().await;
    let mut buf = [0u8; 4096];
    let mut drained = 0;
    while drained < DRAIN_AFTER_REPLY_BYTES {
        match stream.try_read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
}

impl Conn {
    /// The project check (final ruling, [`ProjectCheck::check`]). Run at each hello and on the
    /// idle tick.
    async fn check_project(&self) -> bool {
        self.check.check_async().await
    }

    /// The build step, under the lock that changes the active client count. Another build alone
    /// removes the run files, before its `exiting` reply, and stops the daemon; beside another
    /// connection or admitted HTTP work it latches the replacement, publishes its build for the
    /// HTTP replies' W_DAEMON_BUILD, and is served.
    fn check_build(&self, build: &str) -> BuildCheck {
        let mut check = BuildCheck::Serve;
        self.keepers.update(|k| {
            if k.leaving.load(Ordering::SeqCst) {
                check = BuildCheck::Leaving;
            } else if build != self.build {
                // this connection is one of them
                if k.active() == 1 {
                    k.leaving.store(true, Ordering::SeqCst);
                    // under the keepers' lock: one try at the start lock, and no wait
                    self.check.leave(false);
                    check = BuildCheck::Replace;
                } else {
                    k.replace.store(true, Ordering::SeqCst);
                    let _ = k.newer_build.set(build.to_string());
                }
            }
        });
        if check == BuildCheck::Replace {
            log(&format!(
                "a client of build {build} arrived with no other connection; exiting to be replaced"
            ));
            let _ = self.reason.set(ExitReason::BuildReplaced);
            self.info.stop.send_replace(true);
        }
        check
    }

    /// The version step of a client of another version, under the lock that admits sessions
    /// ([`Self::admit`]). With no session open, or the daemon leaving already, the daemon leaves:
    /// it is marked leaving and its run files and reason go, before the `exiting` reply. The client
    /// spawns a successor as soon as it reads that reply, and the successor's run files must not
    /// be removed by `run`'s cleanup afterwards; a stop that comes once the client has read the
    /// reply finds the reason set. From the mark on, every hello hears `exiting`: on Windows the
    /// pipe's name stays until the stop, and a session opened there would end with this daemon.
    /// False when a session is open: the client is refused.
    fn leave_for_version(&self) -> bool {
        let mut leave = false;
        self.keepers.update(|k| {
            if k.leaving.load(Ordering::SeqCst) || self.info.sessions.is_empty() {
                k.leaving.store(true, Ordering::SeqCst);
                // under the keepers' lock: one try at the start lock, and no wait
                self.check.leave(false);
                let _ = self.reason.set(ExitReason::VersionReplaced);
                leave = true;
            }
        });
        leave
    }

    /// Opens the session of a client past its hello, under the keepers' lock, unless the daemon
    /// is leaving to be replaced: then `None`, and the client hears `exiting`. So a client of
    /// another version either finds this session open and is refused, or makes the daemon leave
    /// before this client is admitted.
    fn admit(&self, hello: &crate::hello::Hello, peer: sys::Account) -> Option<SessionInfo> {
        let mut session = None;
        self.keepers.update(|k| {
            if !k.leaving.load(Ordering::SeqCst) {
                session = Some(self.info.sessions.insert(
                    hello.proto,
                    hello.version.clone(),
                    hello.build.clone(),
                    hello.cwd.clone(),
                    peer,
                ));
            }
        });
        session
    }

    async fn serve(self: Arc<Self>, mut stream: sys::Stream, mut end: ConnEnd) {
        // (a) the peer check
        let peer = match sys::check_client(&stream, self.expected_account) {
            Ok(process) => process.account(),
            Err(refusal) => {
                log(&refusal);
                return;
            }
        };
        // (b) the hello; a stop closes a connection still in it
        let mut stop = self.info.stop.subscribe();
        if *stop.borrow_and_update() {
            return;
        }
        let read = tokio::select! {
            biased;
            _ = stop.changed() => return,
            read = read_hello(&mut stream) => read,
        };
        let hello = match read {
            Ok(h) => h,
            Err(error) => {
                close_after_reply(stream, &HelloReply::Refused { error }).await;
                return;
            }
        };
        // (c) the project. A daemon whose own `.rdy` is gone or replaced (the project deleted,
        // moved away, restored from a copy) stops: it refuses every hello as stopping, after its
        // socket is removed, so the client's retry starts the project's own daemon. A client of
        // another project (a copy's stale record) never gets a session, and never makes this
        // daemon exit to be replaced.
        if self.check_project().await {
            let error = another_project(
                &self.files.socket(&self.run),
                &self.root,
                self.info.pid,
                true,
            );
            close_after_reply(stream, &HelloReply::Refused { error }).await;
            return;
        }
        if hello.project != self.project {
            log(&format!(
                "refused a client of another project ({})",
                hello.project
            ));
            let error = another_project(
                &self.files.socket(&self.run),
                &self.root,
                self.info.pid,
                false,
            );
            close_after_reply(stream, &HelloReply::Refused { error }).await;
            return;
        }
        // (d) the version handshake
        if hello.version != self.version {
            if self.leave_for_version() {
                let reply = HelloReply::Exiting {
                    version: self.version.clone(),
                };
                if let Some(pause) = &self.exiting_pause {
                    pause.reached.notify_one();
                    pause.release.notified().await;
                }
                close_after_reply(stream, &reply).await;
                log(&format!(
                    "a client of version {} arrived with no sessions; exiting to be replaced",
                    hello.version
                ));
                self.info.stop.send_replace(true);
            } else {
                let error = ErrorReply::new(
                    E_DAEMON_VERSION,
                    format!(
                        "the running daemon is rdy {}, this client is rdy {}",
                        self.version, hello.version
                    ),
                    "close the other sessions or run rdy serve --stop",
                );
                close_after_reply(stream, &HelloReply::Refused { error }).await;
            }
            return;
        }
        // (d2) the build: the same version, so its shape and then its value
        if !valid_build(&hello.build) {
            close_after_reply(stream, &HelloReply::Refused { error: bad_build() }).await;
            return;
        }
        if self.check_build(&hello.build) != BuildCheck::Serve {
            let reply = HelloReply::Exiting {
                version: self.version.clone(),
            };
            close_after_reply(stream, &reply).await;
            return;
        }
        // (d3) the optional tool set, bounded and parsed before anything is served
        let mcp_tools = match hello.tool_set() {
            Ok(set) => set,
            Err(error) => {
                close_after_reply(stream, &HelloReply::Refused { error }).await;
                return;
            }
        };
        // (e) starting, then ready
        if !self.wait_ready(&mut stream).await {
            return;
        }
        let Some(session) = self.admit(&hello, peer) else {
            let reply = HelloReply::Exiting {
                version: self.version.clone(),
            };
            close_after_reply(stream, &reply).await;
            return;
        };
        end.session = Some(session.clone());
        // the host's start of the session (a pack reload) before `ready`; a stop closes the
        // connection, and one `starting` reply goes out if it takes a while
        if !self.start_session(&mut stream, &session, &mut stop).await {
            return;
        }
        let ready = HelloReply::Ready {
            version: self.version.clone(),
            build: self.build.clone(),
            session: session.id,
        };
        if write_reply(&mut stream, &ready).await.is_err() {
            return;
        }
        // (f) the protocol
        match hello.proto {
            Proto::Ctl => {
                let (mut r, mut w) = sys::split(stream);
                let handler = Arc::clone(&self.handler);
                if let Err(e) = serve_ctl(&mut r, &mut w, session, handler, self.info.clone()).await
                    && !is_hang_up(&e)
                {
                    log(&format!("ctl session ended with an error: {e}"));
                }
                // the session ends before the connection closes: a client that reads the close
                // and connects again at once (a client of another version too) finds it gone
                drop(end);
                drop((r, w));
            }
            Proto::Mcp => {
                let id = session.id;
                // the signing channel comes out of the connection here; the pump joins the
                // service's stream and the channel to the connection. It holds the connection,
                // so this task runs it itself: the connection is closed when this task ends
                let crate::signing_transport::HostMcp {
                    stream,
                    agent,
                    mut pump,
                } = crate::signing_transport::host_mcp(stream);
                // spawned so a panic in the handler's future surfaces as a JoinError here
                let mut task = AbortOnDrop(tokio::spawn(
                    self.handler
                        .mcp_with_tools(session, stream, agent, mcp_tools),
                ));
                let served = async {
                    let mut pumped = false;
                    let joined = loop {
                        tokio::select! {
                            joined = &mut task.0 => break joined,
                            () = &mut pump, if !pumped => pumped = true,
                        }
                    };
                    if let Err(e) = joined
                        && e.is_panic()
                    {
                        log(&format!("mcp session {id} panicked"));
                    }
                    // the service's last bytes reach the connection before it closes
                    if !pumped {
                        pump.as_mut().await;
                    }
                };
                // on a stop the session's future is aborted (its drop) and the pump is dropped,
                // which closes the stream under it
                tokio::select! {
                    biased;
                    _ = stop.changed() => {}
                    () = served => {}
                }
            }
        }
        // (f) runs in `end`'s drop
    }

    /// Awaits `Handler::session_started`. Past `PROGRESS_MIN_INTERVAL` it writes one `starting`
    /// reply (`reloading the pack`) and keeps waiting. False on a stop or a write error.
    async fn start_session(
        &self,
        stream: &mut sys::Stream,
        session: &SessionInfo,
        stop: &mut watch::Receiver<bool>,
    ) -> bool {
        if *stop.borrow_and_update() {
            return false;
        }
        let mut started = self.handler.session_started(session);
        let progress_at = tokio::time::sleep(PROGRESS_MIN_INTERVAL);
        tokio::pin!(progress_at);
        let mut told = false;
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => return false,
                () = &mut started => return true,
                () = &mut progress_at, if !told => {
                    told = true;
                    let reply = HelloReply::Starting {
                        progress: "reloading the pack".into(),
                    };
                    if write_reply(stream, &reply).await.is_err() {
                        return false;
                    }
                }
            }
        }
    }

    /// Writes `starting` replies until ready (true), or returns false on a stop or a write
    /// error. Ready is sent by the caller; `starting` replies are at least
    /// `PROGRESS_MIN_INTERVAL` apart and carry the latest progress.
    async fn wait_ready(&self, stream: &mut sys::Stream) -> bool {
        let mut status = self.readiness.subscribe();
        let mut stop = self.info.stop.subscribe();
        if *stop.borrow_and_update() {
            return false;
        }
        loop {
            let progress = match &*status.borrow_and_update() {
                Status::Ready => return true,
                Status::Starting(p) => p.clone(),
            };
            if write_reply(stream, &HelloReply::Starting { progress })
                .await
                .is_err()
            {
                return false;
            }
            let earliest_next = tokio::time::Instant::now() + PROGRESS_MIN_INTERVAL;
            // wait for a change
            tokio::select! {
                biased;
                _ = stop.changed() => return false,
                changed = status.changed() => if changed.is_err() { return false },
            }
            // coalesce progress until the interval has passed; ready goes out at once
            loop {
                if matches!(*status.borrow(), Status::Ready) {
                    return true;
                }
                tokio::select! {
                    biased;
                    _ = stop.changed() => return false,
                    _ = tokio::time::sleep_until(earliest_next) => break,
                    changed = status.changed() => if changed.is_err() { return false },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Attempt, Client, connect};
    use crate::ctl::CtlRequest;
    use crate::hello::{Hello, PROTO_VERSION};
    use rdy_engine::signing_crypto::SigningAgent;
    use rdy_store::start_lock::StartGuard;
    use serde_json::Value;
    use std::fs;

    /// Answers nothing that matters: these tests are about the daemon around it.
    struct Quiet;

    impl Handler for Quiet {
        fn ctl(
            &self,
            _: &SessionInfo,
            _: CtlRequest,
            _: Arc<dyn SigningAgent>,
        ) -> Result<Value, ErrorReply> {
            Ok(Value::Null)
        }
    }

    const VERSION: &str = "1.0.0";

    /// A directory with a `.rdy`, and its run dir.
    fn project() -> (tempfile::TempDir, RunDir) {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join(".rdy")).unwrap();
        let run = RunDir::of_project(d.path());
        (d, run)
    }

    async fn bound(run: &RunDir) -> Daemon {
        let config = DaemonConfig::new(run.clone(), VERSION.to_string());
        let mut daemon = Daemon::new(config, Arc::new(Quiet));
        daemon.bind().await.unwrap();
        daemon
    }

    fn hello(project: ProjectId) -> Hello {
        Hello {
            mcp_tools: None,
            rdy: PROTO_VERSION,
            version: VERSION.to_string(),
            build: crate::BUILD.to_string(),
            proto: Proto::Ctl,
            cwd: std::env::temp_dir(),
            project,
        }
    }

    /// D-A6ZZA on every endpoint: a client of another project is refused and changes nothing; once
    /// the project's `.rdy` is replaced, the daemon says it is stopping and goes, and its endpoint
    /// with it, so the new project's daemon can take the same name.
    #[tokio::test]
    async fn wx17_project_replacement_stops_the_old_daemon() {
        let (d, run) = project();
        let (_other_dir, other) = project();
        let daemon = bound(&run).await;
        let handle = daemon.handle();
        let endpoint = handle.socket();
        daemon.readiness().ready();
        let serving = tokio::spawn(daemon.run());

        let Attempt::Refused(e) = connect(&run, &hello(other.project_id().unwrap())).await else {
            panic!("a client of another project is refused");
        };
        assert_eq!(e.code, E_DAEMON_START);
        assert_eq!(
            e.message,
            format!(
                "the daemon on {} serves another project ({}, process {})",
                endpoint.display(),
                rdy_store::pio::display_path(&run.root()),
                std::process::id()
            )
        );
        assert_eq!(e.extra.get("stopping"), None);
        assert_eq!(
            sys::endpoint_liveness(&endpoint).await,
            sys::Liveness::Live,
            "that client changes nothing"
        );

        fs::rename(d.path().join(".rdy"), d.path().join(".rdy-old")).unwrap();
        fs::create_dir(d.path().join(".rdy")).unwrap();
        let new = run.project_id().unwrap();
        match connect(&run, &hello(new)).await {
            Attempt::Refused(e) => {
                assert_eq!(
                    e.fix,
                    format!(
                        "that daemon is stopping; run the command again. If it keeps answering, end process {}",
                        std::process::id()
                    )
                );
                assert_eq!(e.extra.get("stopping"), Some(&Value::Bool(true)));
            }
            // a socket in the run dir went away with the old `.rdy`: the idle check finds it
            Attempt::NoDaemon(_) => handle.tick(),
            _ => panic!("no session on a replaced project"),
        }
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::ProjectGone);
        assert_eq!(sys::endpoint_liveness(&endpoint).await, sys::Liveness::Gone);
        // D-BHHAH: the old daemon holds the project's root lock until its drain ends, so the new
        // project's daemon binds only after it
        handle.drained();
        assert_eq!(bound(&run).await.handle().socket(), run.socket());
    }

    /// A daemon's cleanup takes only what is still its own, whichever way it stops. What a successor
    /// wrote stays; a daemon with no successor leaves nothing.
    #[tokio::test]
    async fn wx17_old_cleanup_keeps_the_new_run_files() {
        let (_d, run) = project();
        let (_other_dir, other) = project();
        let daemon = bound(&run).await;
        let handle = daemon.handle();
        let endpoint = handle.socket();
        let own = run.project_id().unwrap().to_string();
        let record = fs::read_to_string(run.socket_record()).unwrap();
        let next_record = record.replace(&own, &other.project_id().unwrap().to_string());
        assert_ne!(record, next_record);
        crate::socket::write_run_file(&run.socket_record(), next_record.as_bytes()).unwrap();
        let pid = std::process::id();
        let next_pid = fs::read_to_string(run.pid_file()).unwrap().replacen(
            &pid.to_string(),
            &(pid + 1).to_string(),
            1,
        );
        crate::socket::write_run_file(&run.pid_file(), next_pid.as_bytes()).unwrap();
        // a socket can be replaced under its daemon; a pipe's name stays with its first instance
        let next_endpoint = sys::clear_endpoint(&endpoint)
            .and_then(|()| sys::bind_endpoint(&endpoint))
            .ok();

        handle.stop();

        assert_eq!(
            fs::read_to_string(run.socket_record()).unwrap(),
            next_record
        );
        assert_eq!(fs::read_to_string(run.pid_file()).unwrap(), next_pid);
        if next_endpoint.is_some() {
            assert!(
                fs::symlink_metadata(&endpoint).is_ok(),
                "the successor's socket"
            );
        }
        drop(next_endpoint);
        drop(daemon);
        fs::remove_file(run.socket_record()).unwrap();
        fs::remove_file(run.pid_file()).unwrap();
        // the other half of the rule: a daemon removes its own, on each of its ways out
        let _ = sys::remove_endpoint(&endpoint);

        // D-BHHAH: the old daemon's drain ends before another binds
        handle.drained();
        let alone = bound(&run).await;
        let handle = alone.handle();
        handle.stop();
        assert!(!run.socket_record().exists());
        assert!(!run.pid_file().exists());
        drop(alone);
        assert_eq!(sys::endpoint_liveness(&endpoint).await, sys::Liveness::Gone);
    }

    /// D-BHHAH: a daemon takes the project's root lock when it binds and holds it through its stop
    /// until the host's drain ends; a second daemon of the project is refused while it holds it,
    /// and binds once the drain has ended.
    #[tokio::test]
    async fn bhhah_a_bind_holds_the_root_lock_until_the_drain_ends() {
        let (_d, run) = project();
        let root = run.root();
        assert!(RootLock::try_take(&root).unwrap().is_some(), "free before");
        let daemon = bound(&run).await;
        let handle = daemon.handle();
        assert!(
            RootLock::try_take(&root).unwrap().is_none(),
            "the bind holds it"
        );
        // a second daemon of the project is refused, and made nothing
        let mut second = Daemon::new(
            DaemonConfig::new(run.clone(), VERSION.to_string()),
            Arc::new(Quiet),
        );
        let e = second.bind().await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e}");
        drop(second);

        daemon.readiness().ready();
        let serving = tokio::spawn(daemon.run());
        handle.stop();
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::Stopped);
        assert!(
            RootLock::try_take(&root).unwrap().is_none(),
            "a stopped daemon holds it until the drain ends"
        );
        handle.drained();
        assert!(
            RootLock::try_take(&root).unwrap().is_some(),
            "the drain's end frees it"
        );
        drop(bound(&run).await);
    }

    /// D-BHHAH: with the whole `.rdy` removed under a live daemon, the root lock still holds. It
    /// is what stays in the way of a load and of a successor, with the start lock and the socket
    /// gone with `.rdy`. The project check ends the daemon (`ProjectGone`); its drain frees the
    /// lock.
    #[tokio::test]
    async fn bhhah_the_root_lock_holds_when_the_rdy_is_removed() {
        let (d, run) = project();
        let root = run.root();
        let daemon = bound(&run).await;
        let handle = daemon.handle();
        daemon.readiness().ready();
        let serving = tokio::spawn(daemon.run());

        fs::remove_dir_all(d.path().join(".rdy")).unwrap();
        assert!(
            RootLock::try_take(&root).unwrap().is_none(),
            "after the loss"
        );
        assert!(
            handle.check_project_async().await,
            "the check sees the loss"
        );
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::ProjectGone);
        assert!(
            RootLock::try_take(&root).unwrap().is_none(),
            "held until the drain ends, with no `.rdy` standing"
        );
        handle.drained();
        assert!(RootLock::try_take(&root).unwrap().is_some());
    }

    /// Blocks each request in `ctl` until the test lets it go: a write in flight.
    struct Holding {
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl Handler for Holding {
        fn ctl(
            &self,
            _: &SessionInfo,
            _: CtlRequest,
            _: Arc<dyn SigningAgent>,
        ) -> Result<Value, ErrorReply> {
            if let Some(entered) = self.entered.lock().unwrap().take() {
                let _ = entered.send(());
            }
            if let Some(release) = self.release.lock().unwrap().take() {
                let _ = release.blocking_recv();
            }
            Ok(Value::Null)
        }
    }

    /// p-3MJBQ on a project check (D-A6ZZA, D-6JZ5V): a client keeps waiting while `daemon.pid`
    /// names a live process, so a daemon that the check stops keeps that file until its writes in
    /// flight have drained. The socket record goes at once, so no new client reaches it.
    #[tokio::test]
    async fn s2_run_files_stay_until_in_flight_writes_drain() {
        let (d, run) = project();
        let store = d.path().join(".rdy").join(STORE_DIR);
        fs::create_dir(&store).unwrap();
        fs::write(store.join("lock"), b"").unwrap();
        let (entered, in_flight) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let handler = Arc::new(Holding {
            entered: Mutex::new(Some(entered)),
            release: Mutex::new(Some(released)),
        });
        started(&run);
        let mut daemon = Daemon::new(DaemonConfig::new(run.clone(), VERSION.to_string()), handler);
        daemon.bind().await.unwrap();
        let handle = daemon.handle();
        daemon.readiness().ready();
        let serving = tokio::spawn(daemon.run());
        let project = run.project_id().unwrap();

        let Attempt::Ready(mut writer) = connect(&run, &hello(project)).await else {
            panic!("the writer gets a session");
        };
        let write = tokio::spawn(async move { writer.ctl("write", Value::Null).await });
        in_flight.await.unwrap();

        // the store moved under the live writer; the next hello's project check sees it
        fs::rename(&store, d.path().join("store-aside")).unwrap();
        let Attempt::Refused(e) = connect(&run, &hello(project)).await else {
            panic!("a hello after the move is refused");
        };
        assert_eq!(e.extra.get("stopping"), Some(&Value::Bool(true)));
        assert!(!run.socket_record().exists(), "no new client reaches it");
        assert_eq!(
            run.pid_named(),
            Some(std::process::id()),
            "daemon.pid stays while the write is in flight"
        );

        release.send(()).unwrap();
        assert_eq!(write.await.unwrap().unwrap(), Value::Null);
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::ProjectGone);
        assert_eq!(
            run.pid_named(),
            Some(std::process::id()),
            "daemon.pid stays until the host's last write has ended"
        );
        handle.drained();
        assert!(!run.pid_file().exists());
    }

    /// The file an old writer opens by its store's path once its write is let go: what a segment
    /// roll does (`SegmentLog::roll`), into whatever store stands at that path then.
    const OLD_SEGMENT: &str = "old-writer.seg";

    /// The old writer of a store that moved: it holds a write in flight until the test lets it
    /// go, then opens [`OLD_SEGMENT`] in the directory its store had, and keeps whether it could.
    struct OldWriter {
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        store: PathBuf,
        rolled: Mutex<Option<bool>>,
    }

    type Release = tokio::sync::oneshot::Sender<()>;
    type InFlight = tokio::sync::oneshot::Receiver<()>;

    impl OldWriter {
        fn new(store: &Path) -> (Arc<OldWriter>, InFlight, Release) {
            let (entered, in_flight) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            let writer = Arc::new(OldWriter {
                entered: Mutex::new(Some(entered)),
                release: Mutex::new(Some(released)),
                store: store.to_path_buf(),
                rolled: Mutex::new(None),
            });
            (writer, in_flight, release)
        }

        /// Whether its roll opened a file; `None` before the write was let go.
        fn rolled(&self) -> Option<bool> {
            *self.rolled.lock().unwrap()
        }
    }

    impl OldWriter {
        /// The write: held until the test lets it go, then the roll.
        fn write(&self) {
            if let Some(entered) = self.entered.lock().unwrap().take() {
                let _ = entered.send(());
            }
            let Some(release) = self.release.lock().unwrap().take() else {
                return;
            };
            let _ = release.blocking_recv();
            let opened = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.store.join(OLD_SEGMENT));
            *self.rolled.lock().unwrap() = Some(opened.is_ok());
        }
    }

    impl Handler for OldWriter {
        fn ctl(
            &self,
            _: &SessionInfo,
            _: CtlRequest,
            _: Arc<dyn SigningAgent>,
        ) -> Result<Value, ErrorReply> {
            self.write();
            Ok(Value::Null)
        }
    }

    /// The host's writer thread: starts the write of an [`OldWriter`] on a thread of its own and
    /// answers at once, as a host's writer does once its client has gone. The write outlives the
    /// connection that asked for it, so the daemon can stop (idle, replaced) with it in flight.
    struct Detached(Arc<OldWriter>);

    impl Handler for Detached {
        fn ctl(
            &self,
            _: &SessionInfo,
            _: CtlRequest,
            _: Arc<dyn SigningAgent>,
        ) -> Result<Value, ErrorReply> {
            let old = Arc::clone(&self.0);
            std::thread::spawn(move || old.write());
            Ok(Value::Null)
        }
    }

    /// A store directory with its lock file, in the project at `root`: what the project check
    /// watches (`project_parts`).
    fn fake_store(root: &Path) -> PathBuf {
        let store = root.join(".rdy").join(STORE_DIR);
        fs::create_dir(&store).unwrap();
        fs::write(store.join("lock"), b"").unwrap();
        store
    }

    /// The start lock a real start makes in `run` before its daemon binds (`serve`'s own start, a
    /// client's start), then lets go once the daemon owns the project.
    fn started(run: &RunDir) {
        drop(StartGuard::try_take(run.rdy_dir()).unwrap().unwrap());
    }

    /// A daemon of `run` with `handler` and `start_timeout`, started, bound, ready and running.
    async fn serving(
        run: &RunDir,
        handler: Arc<dyn Handler>,
        start_timeout: Duration,
    ) -> (
        DaemonHandle,
        tokio::task::JoinHandle<io::Result<ExitReason>>,
    ) {
        started(run);
        let mut config = DaemonConfig::new(run.clone(), VERSION.to_string());
        config.start_timeout = start_timeout;
        let mut daemon = Daemon::new(config, handler);
        daemon.bind().await.unwrap();
        let handle = daemon.handle();
        daemon.readiness().ready();
        (handle, tokio::spawn(daemon.run()))
    }

    /// A write in flight on `run`'s daemon, then `store` moved aside under it, then a hello whose
    /// project check sees the move: the daemon is draining. Returns the write's task.
    async fn drain_with_a_write_in_flight(
        run: &RunDir,
        store: &Path,
        in_flight: InFlight,
    ) -> tokio::task::JoinHandle<Result<Value, ErrorReply>> {
        let project = run.project_id().unwrap();
        let Attempt::Ready(mut writer) = connect(run, &hello(project)).await else {
            panic!("the writer gets a session");
        };
        let write = tokio::spawn(async move { writer.ctl("write", Value::Null).await });
        in_flight.await.unwrap();
        fs::rename(store, store.with_file_name("store-aside")).unwrap();
        let Attempt::Refused(e) = connect(run, &hello(project)).await else {
            panic!("a hello after the move is refused");
        };
        assert_eq!(e.extra.get("stopping"), Some(&Value::Bool(true)));
        write
    }

    /// A dump of a new project, written in `dir`.
    fn dump_of_a_new_project(dir: &Path) -> PathBuf {
        let source = dir.join("source");
        fs::create_dir(&source).unwrap();
        let r = rdy_engine::Rdy::init(&source, "rdy-standard").unwrap();
        let file = dir.join("p.rdydump");
        r.read().dump(&file).unwrap();
        r.close().unwrap();
        file
    }

    /// What a test runs inside a load's daemon probe of its project, once.
    type ProbeHook = Box<dyn FnOnce() + Send>;

    static PROBE_HOOKS: Mutex<Vec<(PathBuf, ProbeHook)>> = Mutex::new(Vec::new());

    /// The probe `rdy` sets in `main` (`client::live_daemon`), after the hook a test set for the
    /// project, if any.
    fn probe(project: &Path) -> Option<u32> {
        let hook = {
            let mut hooks = PROBE_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
            hooks
                .iter()
                .position(|(p, _)| p == project)
                .map(|i| hooks.swap_remove(i).1)
        };
        if let Some(hook) = hook {
            hook();
        }
        crate::client::live_daemon(project)
    }

    /// `rdy_engine::load::load` on a blocking thread, with the probe set.
    async fn load(
        file: &Path,
        project: &Path,
    ) -> Result<rdy_engine::load::LoadSummary, rdy_engine::RdyError> {
        rdy_engine::load::set_daemon_probe(probe);
        let (file, project) = (file.to_path_buf(), project.to_path_buf());
        tokio::task::spawn_blocking(move || rdy_engine::load::load(&file, &project))
            .await
            .unwrap()
    }

    /// The error of `out`, which must have failed for the reason `what` names. The success types
    /// here have no `Debug`, so `expect_err` does not apply.
    fn failed<T, E>(out: Result<T, E>, what: &str) -> E {
        match out {
            Err(e) => e,
            Ok(_) => panic!("{what}"),
        }
    }

    /// D-122E5 on KNOWN-ISSUES 1539: a daemon whose store moved under a write in flight takes the
    /// start lock before its socket and record go, and holds it until its drain ends. A fast load
    /// then places no store, so the old writer's segment roll finds none at its path. Once the
    /// drain has ended the load goes ahead, and its store holds nothing of the old writer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn s3_a_load_waits_for_a_draining_daemon() {
        let (d, run) = project();
        let scratch = tempfile::tempdir().unwrap();
        let dump = dump_of_a_new_project(scratch.path());
        let store = fake_store(d.path());
        let (old, in_flight, release) = OldWriter::new(&store);
        let (handle, serving) = serving(
            &run,
            Arc::clone(&old) as Arc<dyn Handler>,
            crate::client::DEFAULT_START_TIMEOUT,
        )
        .await;
        let write = drain_with_a_write_in_flight(&run, &store, in_flight).await;

        let e = failed(load(&dump, d.path()).await, "the load waits");
        assert_eq!(e.code, rdy_engine::E_LOCKED, "{e:?}");
        assert!(
            !store.exists(),
            "no store is placed while the old writer drains"
        );

        release.send(()).unwrap();
        let _ = write.await;
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::ProjectGone);
        assert_eq!(
            old.rolled(),
            Some(false),
            "the roll finds no store at its path"
        );
        handle.drained();

        load(&dump, d.path()).await.unwrap();
        assert!(store.is_dir(), "the loaded store");
        assert!(!store.join(OLD_SEGMENT).exists());
    }

    /// D-122E5 item 4: the client's retry after a `stopping` refusal waits at the start lock the
    /// draining daemon holds, so it starts no successor on the new store until the drain ends. A
    /// start timeout of zero makes the wait one try.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn s3_a_successor_waits_for_the_draining_daemon() {
        let (d, run) = project();
        let store = fake_store(d.path());
        let (old, in_flight, release) = OldWriter::new(&store);
        let (handle, serving) = serving(&run, old, crate::client::DEFAULT_START_TIMEOUT).await;
        let write = drain_with_a_write_in_flight(&run, &store, in_flight).await;

        let spawns = Arc::new(AtomicUsize::new(0));
        let start = |spawns: &Arc<AtomicUsize>| {
            let spawns = Arc::clone(spawns);
            let mut o = crate::client::StartOptions::new(
                VERSION.to_string(),
                Proto::Ctl,
                d.path().to_path_buf(),
                Box::new(move |_: &RunDir| {
                    spawns.fetch_add(1, Ordering::SeqCst);
                    Err(io::Error::other("no daemon in this test"))
                }),
            );
            o.start_timeout = Duration::ZERO;
            o
        };
        let e = failed(
            crate::client::connect_or_start(&run, start(&spawns)).await,
            "no successor while the old writer drains",
        );
        assert_eq!(e.code, E_DAEMON_START, "{e:?}");
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        assert!(
            StartGuard::try_take(run.rdy_dir()).unwrap().is_none(),
            "a successor's own start waits at the same lock"
        );

        release.send(()).unwrap();
        let _ = write.await;
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::ProjectGone);
        handle.drained();

        let e = failed(
            crate::client::connect_or_start(&run, start(&spawns)).await,
            "this test's spawn fails",
        );
        assert_eq!(
            e.message,
            "could not start the daemon: no daemon in this test"
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 1, "the drain has ended");
    }

    /// D-122E5 item 3: a daemon that cannot take the start lock within its start timeout keeps its
    /// socket, its record and its pid file, drains and exits, so a load finds a live peer. They go
    /// when the host's drain ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn s3_a_held_start_lock_keeps_the_socket_until_exit() {
        let (d, run) = project();
        let store = fake_store(d.path());
        let (old, in_flight, release) = OldWriter::new(&store);
        let (handle, serving) = serving(&run, old, Duration::ZERO).await;
        let socket = handle.socket();
        let pid = std::process::id();
        // another holder of the start lock: a load at its target check
        let held = StartGuard::try_take(run.rdy_dir()).unwrap().unwrap();
        let write = drain_with_a_write_in_flight(&run, &store, in_flight).await;

        assert_eq!(run.recorded_socket(), Some(socket.clone()));
        assert_eq!(run.pid_named(), Some(pid));
        assert_eq!(
            crate::client::live_daemon(d.path()),
            Some(pid),
            "a load finds a live peer"
        );

        release.send(()).unwrap();
        let _ = write.await;
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::ProjectGone);
        assert_eq!(
            run.recorded_socket(),
            Some(socket.clone()),
            "until the host's drain ends"
        );
        assert_eq!(run.pid_named(), Some(pid));
        handle.drained();
        assert!(!run.socket_record().exists());
        assert!(!run.pid_file().exists());
        assert_eq!(sys::endpoint_liveness(&socket).await, sys::Liveness::Gone);
        assert!(held.guards(run.rdy_dir()), "the holder's lock is untouched");
    }

    /// A daemon that keeps its socket through its drain, after `run` has returned: the start
    /// lock is another's (the returned guard) and the daemon's start timeout is zero.
    async fn returned_with_its_socket_kept(
        run: &RunDir,
        store: &Path,
    ) -> (DaemonHandle, StartGuard) {
        let (old, in_flight, release) = OldWriter::new(store);
        let (handle, serving) = serving(run, old, Duration::ZERO).await;
        let held = StartGuard::try_take(run.rdy_dir()).unwrap().unwrap();
        let write = drain_with_a_write_in_flight(run, store, in_flight).await;
        release.send(()).unwrap();
        let _ = write.await;
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::ProjectGone);
        (handle, held)
    }

    /// 16 probes in turn, then 16 at once: each finds this process's daemon.
    fn every_probe_finds_the_daemon(project: &Path) {
        const PROBES: usize = 16;
        let pid = Some(std::process::id());
        for i in 0..PROBES {
            assert_eq!(
                crate::client::live_daemon(project),
                pid,
                "probe {i} in turn"
            );
        }
        let together = std::sync::Barrier::new(PROBES);
        let found: Vec<_> = std::thread::scope(|s| {
            let probes: Vec<_> = (0..PROBES)
                .map(|_| {
                    s.spawn(|| {
                        together.wait();
                        crate::client::live_daemon(project)
                    })
                })
                .collect();
            probes.into_iter().map(|p| p.join().unwrap()).collect()
        });
        assert_eq!(found, vec![pid; PROBES], "probes at once");
    }

    /// FAC-1473: a socket kept through a drain answers every probe, not only the first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fac1473_every_probe_finds_a_draining_daemon() {
        let (d, run) = project();
        let store = fake_store(d.path());
        let (handle, held) = returned_with_its_socket_kept(&run, &store).await;
        let socket = handle.socket();

        every_probe_finds_the_daemon(d.path());

        handle.drained();
        assert!(!run.socket_record().exists());
        assert!(!run.pid_file().exists());
        // on Windows the instance that waited closes on this runtime
        tokio::time::timeout(BARRIER, sys::dropped_ends_closed(&socket))
            .await
            .expect("the kept listener closes")
            .unwrap();
        assert_eq!(sys::endpoint_liveness(&socket).await, sys::Liveness::Gone);
        drop(held);
    }

    /// FAC-1473: the host drops the daemon's runtime before its store's last write has ended
    /// (`serve`), and the kept socket answers every probe all the same.
    #[test]
    fn fac1473_every_probe_finds_a_drain_that_outlives_the_runtime() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (d, run) = project();
        let store = fake_store(d.path());
        let (handle, held) = runtime.block_on(returned_with_its_socket_kept(&run, &store));
        let socket = handle.socket();
        drop(runtime);

        every_probe_finds_the_daemon(d.path());

        handle.drained();
        assert!(!run.socket_record().exists());
        assert!(!run.pid_file().exists());
        let after = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert_eq!(
            after.block_on(sys::endpoint_liveness(&socket)),
            sys::Liveness::Gone
        );
        drop(held);
    }

    /// Each way an ordinary stop begins (D-122E5).
    #[derive(Clone, Copy, Debug)]
    enum Ordinary {
        /// `DaemonHandle::stop`; the store moved aside before it, or after.
        Stop { move_first: bool },
        /// The `stop` op of a ctl client.
        StopOp,
        /// The idle timer's end.
        Idle,
        /// A hello of another build, alone.
        Build,
        /// A hello of another version, with no session open.
        Version,
    }

    impl Ordinary {
        fn exits(self) -> ExitReason {
            match self {
                Ordinary::Stop { .. } | Ordinary::StopOp => ExitReason::Stopped,
                Ordinary::Idle => ExitReason::Idle,
                Ordinary::Build => ExitReason::BuildReplaced,
                Ordinary::Version => ExitReason::VersionReplaced,
            }
        }

        /// True for the entries that leave the exit reason to the run loop's own word
        /// (`Stopped` is its default), so an idle project check that wins the loop's unbiased
        /// `select!` between the store's move and the loop's sight of the stop would name
        /// `ProjectGone` first. A test keeps a connection open across the move and the stop for
        /// them: no idle project check runs while one is open. The product keeps `ProjectGone`
        /// for that race, the safer word when a store moves.
        fn needs_open_connection(self) -> bool {
            matches!(self, Ordinary::Stop { .. } | Ordinary::StopOp)
        }

        /// Starts the stop of `handle`'s daemon; `open` is the connection the test keeps open for
        /// [`Self::needs_open_connection`].
        async fn begin(self, run: &RunDir, handle: &DaemonHandle, open: Option<&mut Client>) {
            let project = run.project_id().unwrap();
            match self {
                Ordinary::Stop { .. } => handle.stop(),
                Ordinary::StopOp => {
                    let client = open.expect("a session for the stop op");
                    client.ctl("stop", Value::Null).await.unwrap();
                }
                Ordinary::Idle => assert!(handle.expire_idle(), "nothing keeps the daemon"),
                Ordinary::Build => {
                    let other = Hello {
                        build: "0123456789abcdef".to_string(),
                        ..hello(project)
                    };
                    assert_ne!(other.build, crate::BUILD);
                    assert!(matches!(connect(run, &other).await, Attempt::Exiting));
                }
                Ordinary::Version => {
                    let other = Hello {
                        version: "2.0.0".to_string(),
                        ..hello(project)
                    };
                    assert!(matches!(connect(run, &other).await, Attempt::Exiting));
                }
            }
        }
    }

    /// D-122E5 on every ordinary stop: with the host's write in flight, the stop takes the start
    /// lock before its socket record and socket go, and keeps it until the host's drain ends. A
    /// load then places no store while the old writer can still write, nothing it writes reaches a
    /// store of a load, and the load after the drain goes ahead. `held` is a load that has the
    /// lock when the stop comes, with no wait for it: the daemon keeps its record, its socket and
    /// its pid file until the drain instead, so the load finds a live peer.
    async fn an_ordinary_stop_keeps_exclusion(entry: Ordinary, held: bool) {
        let (d, run) = project();
        let scratch = tempfile::tempdir().unwrap();
        let dump = dump_of_a_new_project(scratch.path());
        let store = fake_store(d.path());
        let aside = d.path().join("store-aside");
        let (old, in_flight, release) = OldWriter::new(&store);
        started(&run);
        let mut config = DaemonConfig::new(run.clone(), VERSION.to_string());
        config.idle_timeout = Some(Duration::from_secs(3600));
        config.start_timeout = if held {
            Duration::ZERO
        } else {
            crate::client::DEFAULT_START_TIMEOUT
        };
        let mut daemon = Daemon::new(config, Arc::new(Detached(Arc::clone(&old))));
        daemon.bind().await.unwrap();
        let handle = daemon.handle();
        daemon.readiness().ready();
        let serving = tokio::spawn(daemon.run());
        let socket = handle.socket();
        let pid = std::process::id();

        // a write in flight on the host's writer, its client gone
        let Attempt::Ready(mut writer) = connect(&run, &hello(run.project_id().unwrap())).await
        else {
            panic!("the writer gets a session");
        };
        writer.ctl("write", Value::Null).await.unwrap();
        in_flight.await.unwrap();
        drop(writer);
        wait_for("the writer's connection ends", || {
            handle.connections() == 0 && handle.sessions().is_empty()
        });
        let holder = held.then(|| StartGuard::try_take(run.rdy_dir()).unwrap().unwrap());

        // one connection, open across the move and the stop (`Ordinary::needs_open_connection`)
        let mut open = if entry.needs_open_connection() {
            let Attempt::Ready(client) = connect(&run, &hello(run.project_id().unwrap())).await
            else {
                panic!("a session kept open across the move and the stop");
            };
            Some(client)
        } else {
            None
        };

        let moved_first = matches!(entry, Ordinary::Stop { move_first: true });
        if moved_first {
            fs::rename(&store, &aside).unwrap();
        }
        entry.begin(&run, &handle, open.as_mut()).await;
        if !moved_first {
            fs::rename(&store, &aside).unwrap();
        }
        assert_eq!(serving.await.unwrap().unwrap(), entry.exits(), "{entry:?}");
        drop(open);

        if held {
            assert_eq!(run.recorded_socket(), Some(socket.clone()), "{entry:?}");
            assert_eq!(run.pid_named(), Some(pid), "{entry:?}");
            assert_eq!(
                crate::client::live_daemon(d.path()),
                Some(pid),
                "{entry:?}: a load finds a live peer"
            );
        } else {
            assert!(
                StartGuard::try_take(run.rdy_dir()).unwrap().is_none(),
                "{entry:?}: the stop holds the start lock through the drain"
            );
            assert!(!run.socket_record().exists(), "{entry:?}");
            assert_eq!(run.pid_named(), Some(pid), "{entry:?}: daemon.pid stays");
        }
        let e = failed(load(&dump, d.path()).await, "the load waits");
        assert_eq!(e.code, rdy_engine::E_LOCKED, "{entry:?}: {e:?}");
        assert!(
            !store.exists(),
            "{entry:?}: no store while the writer drains"
        );

        release.send(()).unwrap();
        wait_for("the old writer's roll", || old.rolled().is_some());
        assert_eq!(
            old.rolled(),
            Some(false),
            "{entry:?}: the roll finds no store"
        );
        handle.drained();
        assert!(!run.socket_record().exists(), "{entry:?}");
        assert!(!run.pid_file().exists(), "{entry:?}");
        assert_eq!(sys::endpoint_liveness(&socket).await, sys::Liveness::Gone);
        if let Some(holder) = holder {
            assert!(
                holder.guards(run.rdy_dir()),
                "the holder's lock is untouched"
            );
            drop(holder);
        }

        load(&dump, d.path()).await.unwrap();
        assert!(store.is_dir(), "{entry:?}: the loaded store");
        assert!(!store.join(OLD_SEGMENT).exists(), "{entry:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_stop_then_move_keeps_exclusion_through_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::Stop { move_first: false }, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_move_then_stop_keeps_exclusion_through_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::Stop { move_first: true }, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_the_stop_op_keeps_exclusion_through_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::StopOp, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_the_idle_exit_keeps_exclusion_through_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::Idle, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_a_build_replacement_keeps_exclusion_through_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::Build, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_a_version_replacement_keeps_exclusion_through_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::Version, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_a_stop_that_cannot_lock_keeps_its_socket_until_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::Stop { move_first: false }, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_the_stop_op_that_cannot_lock_keeps_its_socket_until_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::StopOp, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_the_idle_exit_that_cannot_lock_keeps_its_socket_until_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::Idle, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_a_build_replacement_that_cannot_lock_keeps_its_socket_until_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::Build, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn s4_a_version_replacement_that_cannot_lock_keeps_its_socket_until_the_drain() {
        an_ordinary_stop_keeps_exclusion(Ordinary::Version, true).await;
    }

    /// D-122E5 item 2: a load holds the start lock from its target check. A daemon whose project
    /// check comes while the load checks cannot take the lock, so it keeps its socket, and the
    /// load's probe finds it live and refuses the load.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn s3_a_load_holds_the_start_lock_from_its_target_check() {
        let (d, run) = project();
        let scratch = tempfile::tempdir().unwrap();
        let dump = dump_of_a_new_project(scratch.path());
        let store = fake_store(d.path());
        let (handle, serving) = serving(&run, Arc::new(Quiet), Duration::ZERO).await;
        // an open connection: the daemon runs no idle project check of its own
        let Attempt::Ready(held) = connect(&run, &hello(run.project_id().unwrap())).await else {
            panic!("a session");
        };
        fs::rename(&store, d.path().join("store-aside")).unwrap();
        let check = handle.clone();
        PROBE_HOOKS.lock().unwrap().push((
            d.path().to_path_buf(),
            Box::new(move || assert!(check.check_project())),
        ));

        let e = failed(load(&dump, d.path()).await, "the load is refused");
        assert_eq!(e.code, rdy_engine::E_LOCKED, "{e:?}");
        assert!(e.message.starts_with("a daemon still runs for "), "{e:?}");
        assert!(!store.exists());
        drop(held);
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::ProjectGone);
        handle.drained();
        load(&dump, d.path()).await.unwrap();
    }

    /// The project check waits at the start lock on the blocking pool: while another holder keeps
    /// the lock, a task on the same single-thread executor still runs, and the check ends only
    /// after the holder lets go. The events are the order.
    #[tokio::test(flavor = "current_thread")]
    async fn r6209_project_check_does_not_block_the_worker() {
        let (d, run) = project();
        let store = fake_store(d.path());
        let (handle, serving) = serving(&run, Arc::new(Quiet), Duration::from_secs(120)).await;
        // an open connection: the daemon runs no idle project check of its own
        let Attempt::Ready(held_open) = connect(&run, &hello(run.project_id().unwrap())).await
        else {
            panic!("a session");
        };
        let lock = StartGuard::try_take(run.rdy_dir()).unwrap().unwrap();
        fs::rename(&store, d.path().join("store-aside")).unwrap();
        let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
        *handle.check.entered.lock().unwrap() = Some(entered_tx);
        let events = Arc::new(Mutex::new(Vec::new()));
        let check = {
            let (handle, events) = (handle.clone(), Arc::clone(&events));
            tokio::spawn(async move {
                let gone = handle.check_project_async().await;
                events.lock().unwrap().push("check ended");
                gone
            })
        };
        entered.recv().await.expect("the check waits at the lock");
        let other = Arc::clone(&events);
        tokio::spawn(async move { other.lock().unwrap().push("other task ran") })
            .await
            .unwrap();
        drop(lock);
        assert!(check.await.unwrap(), "the project is gone");
        assert_eq!(
            *events.lock().unwrap(),
            vec!["other task ran", "check ended"]
        );
        drop(held_open);
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::ProjectGone);
        handle.drained();
    }

    /// The refusal of a hello that finds the project gone goes out after the check removed the
    /// endpoint: the client that reads it finds no record and no live socket.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r6209_project_gone_reply_follows_endpoint_cleanup() {
        let (d, run) = project();
        let store = fake_store(d.path());
        let (handle, serving) = serving(&run, Arc::new(Quiet), Duration::from_secs(60)).await;
        let socket = handle.socket();
        let project = run.project_id().unwrap();
        // an open connection: the daemon runs no idle project check before the hello's
        let Attempt::Ready(held_open) = connect(&run, &hello(project)).await else {
            panic!("a session");
        };
        fs::rename(&store, d.path().join("store-aside")).unwrap();
        let Attempt::Refused(e) = connect(&run, &hello(project)).await else {
            panic!("a hello after the move is refused");
        };
        assert_eq!(e.extra.get("stopping"), Some(&Value::Bool(true)));
        drop(held_open);
        // this test's own pipe ends (that one, and the refused hello's) close only once the
        // runtime has taken their cancelled reads; the daemon waits for its own in `run`
        tokio::time::timeout(BARRIER, sys::dropped_ends_closed(&socket))
            .await
            .expect("the dropped pipe ends close")
            .unwrap();
        assert_eq!(
            run.recorded_socket(),
            None,
            "the record went before the reply"
        );
        #[cfg(unix)]
        assert_eq!(sys::endpoint_liveness(&socket).await, sys::Liveness::Gone);
        assert_eq!(serving.await.unwrap().unwrap(), ExitReason::ProjectGone);
        // A Windows pipe name lives while any server instance is open; the instances close as serving ends.
        #[cfg(windows)]
        assert_eq!(sys::endpoint_liveness(&socket).await, sys::Liveness::Gone);
        handle.drained();
    }

    /// The child of [`s3_a_killed_draining_daemon_frees_the_lock`]: the project it drains.
    const S3_CHILD_PROJECT: &str = "RDY_S3_CHILD_PROJECT";
    /// The file the child writes once it drains with the start lock held.
    const S3_CHILD_AT: &str = "RDY_S3_CHILD_AT";

    /// A long bound for what a barrier waits on: a failure message, never a measure.
    const BARRIER: Duration = Duration::from_secs(120);

    /// Waits until `f` holds, or panics naming `what` once [`BARRIER`] has passed.
    fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
        let until = Instant::now() + BARRIER;
        while !f() {
            assert!(Instant::now() < until, "never happened: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Kills the child on every way out of the test.
    struct Child(std::process::Child);

    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Not a test on its own: the process [`s3_a_killed_draining_daemon_frees_the_lock`] starts.
    /// It drains a write that never ends, with the start lock held, until it is killed.
    #[test]
    fn s3_child_drains_with_the_start_lock() {
        let (Some(root), Some(at)) = (
            std::env::var_os(S3_CHILD_PROJECT),
            std::env::var_os(S3_CHILD_AT),
        ) else {
            return;
        };
        let root = PathBuf::from(root);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let run = RunDir::of_project(&root);
            let store = root.join(".rdy").join(STORE_DIR);
            let (old, in_flight, _release) = OldWriter::new(&store);
            let (_handle, _serving) =
                serving(&run, old, crate::client::DEFAULT_START_TIMEOUT).await;
            let _write = drain_with_a_write_in_flight(&run, &store, in_flight).await;
            fs::write(&at, std::process::id().to_string()).unwrap();
            std::future::pending::<()>().await;
        });
    }

    /// D-122E5 item 1: the system frees the start lock of a draining daemon that is killed, so the
    /// next start or load is not stuck behind it.
    #[test]
    fn s3_a_killed_draining_daemon_frees_the_lock() {
        let (d, run) = project();
        fake_store(d.path());
        let at = d.path().join("draining");
        let mut child = Child(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "daemon::tests::s3_child_drains_with_the_start_lock",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env(S3_CHILD_PROJECT, d.path())
                .env(S3_CHILD_AT, &at)
                .spawn()
                .unwrap(),
        );
        wait_for("the child drains", || {
            at.exists() || child.0.try_wait().unwrap().is_some()
        });
        assert!(at.exists(), "the child ended before it drained");
        assert!(
            StartGuard::try_take(run.rdy_dir()).unwrap().is_none(),
            "the draining daemon holds the start lock"
        );

        child.0.kill().unwrap();
        child.0.wait().unwrap();
        // the system frees a dead process's locks, on Windows a moment after its end
        wait_for("the start lock is free", || {
            StartGuard::try_take(run.rdy_dir()).unwrap().is_some()
        });
    }

    /// D-EDS38: a message shows a plain drive path, never the `\\?\` prefix of a canonical root.
    #[test]
    fn s2_another_project_message_shows_a_plain_drive_path() {
        let (root, shown) = if cfg!(windows) {
            (Path::new(r"\\?\C:\w\orig"), r"C:\w\orig")
        } else {
            (Path::new("/w/orig"), "/w/orig")
        };
        let socket = Path::new("/tmp/rdy-501/abc.sock");
        for stopping in [false, true] {
            let e = another_project(socket, root, 4242, stopping);
            assert_eq!(
                e.message,
                format!(
                    "the daemon on {} serves another project ({shown}, process 4242)",
                    socket.display()
                )
            );
        }
    }

    /// df3 fix round 2 (ruling task-3-round1): the refusal of a hello from another project. The
    /// final ruling names the process; a daemon whose own project is gone says it is stopping.
    #[test]
    fn df3_the_refusal_of_another_project_names_the_socket_and_the_root() {
        let e = another_project(
            Path::new("/tmp/rdy-501/abc.sock"),
            Path::new("/w/orig"),
            4242,
            false,
        );
        assert_eq!(e.code, E_DAEMON_START);
        assert_eq!(
            e.message,
            "the daemon on /tmp/rdy-501/abc.sock serves another project (/w/orig, process 4242)"
        );
        assert_eq!(
            e.fix,
            "this project's daemon is not running; run rdy serve here, or remove a stale .rdy/run/daemon.sock copied from another project"
        );
        assert_eq!(e.extra.get("stopping"), None);
        let e = another_project(
            Path::new("/tmp/rdy-501/abc.sock"),
            Path::new("/w/orig"),
            4242,
            true,
        );
        assert_eq!(e.code, E_DAEMON_START);
        assert_eq!(
            e.message,
            "the daemon on /tmp/rdy-501/abc.sock serves another project (/w/orig, process 4242)"
        );
        assert_eq!(
            e.fix,
            "that daemon is stopping; run the command again. If it keeps answering, end process 4242"
        );
        assert_eq!(
            e.extra.get("stopping"),
            Some(&serde_json::Value::Bool(true))
        );
    }
}
