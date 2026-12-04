//! Holdout Family 3: lock, drain and socket. A project check, a stop and the loss of `.rdy` never
//! drop writer exclusion: while an old writer can still write, a load of its project blocks or
//! fails busy, and nothing that writer writes reaches the store of a load.
//!
//! Each scenario runs every order of its events, each on a fresh project, in an order drawn from
//! its seed. The rest of a round (how many writes came first, where the write in flight is held,
//! how long the daemon waits at the start lock, how many loads ask) is drawn too. A scenario ends
//! with every round that broke the invariant.

use rdy_daemon::{
    Client, CtlRequest, DEFAULT_START_TIMEOUT, Daemon, DaemonConfig, DaemonHandle, E_BAD_INPUT,
    ErrorReply, ExitReason, Handler, Hello, PROTO_VERSION, Proto, RunDir, SessionInfo,
};
use rdy_engine::signing_crypto::SigningAgent;
use rdy_engine::{E_ALREADY_EXISTS, E_LOCKED, Rdy};
use rdy_model::Hash;
use rdy_qa::daemon::{
    Hosted, connect_ready, move_aside_under_daemon, remove_dir_all_retrying, replace_rdy_dir,
    short_tempdir,
};
use rdy_qa::holdout::{self, Rng};
use rdy_store::Store;
use rdy_store::start_lock::StartGuard;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Barrier, Mutex, MutexGuard};
use std::time::Duration;
use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

/// A hang guard on every wait, far past the work it covers. A load with no answer by then is a
/// load that blocks, which the invariant allows.
const HANG: Duration = Duration::from_secs(120);

/// `items` in a drawn order.
fn shuffled<T: Copy>(rng: &mut Rng, items: &[T]) -> Vec<T> {
    let mut left = items.to_vec();
    let mut drawn = Vec::with_capacity(left.len());
    while !left.is_empty() {
        drawn.push(left.swap_remove(rng.below(left.len())));
    }
    drawn
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn store_of(project: &Path) -> PathBuf {
    project.join(".rdy").join("store")
}

/// A fresh project, and a full dump of it taken before any writer: what a restore loads.
struct Project {
    dir: TempDir,
    dump: PathBuf,
    /// Holds the dump.
    _scratch: TempDir,
}

impl Project {
    fn new() -> Project {
        let dir = short_tempdir();
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let dump = scratch.path().join("p.rdydump");
        let r = Rdy::init(dir.path(), "rdy-standard").expect("init the project");
        r.read().dump(&dump).expect("dump the project");
        r.close().expect("close the project");
        Project {
            dir,
            dump,
            _scratch: scratch,
        }
    }
}

/// Every file under `dir` with its bytes; empty when `dir` is not there.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(at) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&at) else {
            continue;
        };
        for entry in entries {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let bytes = rdy_qa::platform::read_live_file(&path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                let name = path.strip_prefix(dir).expect("under the directory");
                found.insert(name.to_path_buf(), bytes);
            }
        }
    }
    found
}

/// The files that `after` holds and `before` does not hold as they are, and those it lost.
fn changed(
    before: &BTreeMap<PathBuf, Vec<u8>>,
    after: &BTreeMap<PathBuf, Vec<u8>>,
) -> Vec<PathBuf> {
    let mut names: Vec<PathBuf> = after
        .iter()
        .filter(|(name, bytes)| before.get(*name) != Some(*bytes))
        .map(|(name, _)| name.clone())
        .collect();
    names.extend(before.keys().filter(|n| !after.contains_key(*n)).cloned());
    names
}

/// What a load ended with: nothing, or its error's code and text.
type Loaded = Result<(), (String, String)>;

/// A load of `dump` into `project` on a thread of its own, with the probe `rdy` sets in `main`.
fn start_load(dump: &Path, project: &Path) -> Receiver<Loaded> {
    rdy_engine::load::set_daemon_probe(rdy_daemon::live_daemon);
    let (done, out) = mpsc::channel();
    let (dump, project) = (dump.to_path_buf(), project.to_path_buf());
    std::thread::spawn(move || {
        let loaded = rdy_engine::load::load(&dump, &project)
            .map(drop)
            .map_err(|e| (e.code.to_string(), e.to_string()));
        let _ = done.send(loaded);
    });
    out
}

/// What the loads that asked while the old writer lived came to.
enum Asked {
    /// Each one failed busy and placed no store.
    Busy,
    /// One has no answer yet: it waits for the writer.
    Blocked(Receiver<Loaded>),
    /// One did neither: what it did.
    Broke(String),
}

/// The code of a load that fails busy over a store that moved. Where the system refused the move
/// (`moved` false), the store still stands and the load's store check refuses first.
fn busy_code(moved: bool) -> &'static str {
    if moved { E_LOCKED } else { E_ALREADY_EXISTS }
}

/// Asks `count` loads of `project` in turn, `first` standing for the first of them when it has
/// started already. `busy` is the code of a load that fails busy. Stops at the first load that
/// does not.
fn ask(
    dump: &Path,
    project: &Path,
    busy: &str,
    mut first: Option<Receiver<Loaded>>,
    count: usize,
) -> Asked {
    let stood = store_of(project).exists();
    for nth in 1..=count {
        let load = first.take().unwrap_or_else(|| start_load(dump, project));
        match load.recv_timeout(HANG) {
            Ok(Err((code, _))) if code == busy => {
                if store_of(project).exists() != stood {
                    return Asked::Broke(format!("load {nth} failed busy but left a store"));
                }
            }
            Ok(Err((_, e))) => return Asked::Broke(format!("load {nth} failed, not busy: {e}")),
            Ok(Ok(())) => {
                return Asked::Broke(format!(
                    "load {nth} placed a store while the old writer lived"
                ));
            }
            Err(RecvTimeoutError::Timeout) => return Asked::Blocked(load),
            Err(RecvTimeoutError::Disconnected) => panic!("load {nth} panicked"),
        }
    }
    Asked::Busy
}

/// The load after the old writer's end: the one that waited for it, else a new one. It goes ahead.
fn load_after(
    dump: &Path,
    project: &Path,
    blocked: Option<Receiver<Loaded>>,
) -> Result<(), String> {
    let load = blocked.unwrap_or_else(|| start_load(dump, project));
    match load.recv_timeout(HANG) {
        Ok(Ok(())) => Ok(()),
        Ok(Err((_, e))) => Err(format!("the load after the old writer's end failed: {e}")),
        Err(e) => Err(format!(
            "the load after the old writer's end never answered: {e}"
        )),
    }
}

/// Whether `store` holds the object `h`.
fn holds(store: &Store, h: &Hash) -> bool {
    store.has(h).expect("read the store's index")
}

/// Where a write in flight is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
    BeforeWrite,
    AfterWrite,
}

struct Hold {
    at: u64,
    held: Held,
    reached: Sender<()>,
    release: Receiver<()>,
    /// Told once the held write has done all it does.
    done: Sender<()>,
}

/// The old writer of a custom daemon: the project's real store, whose every write starts a new
/// segment, so that each one opens a file by the store's path.
struct Writer {
    store: Mutex<Option<Store>>,
    hold: Mutex<Option<Hold>>,
    /// Every write the store took, by its number.
    written: Mutex<BTreeMap<u64, Hash>>,
}

impl Writer {
    fn write(&self, n: u64) -> Result<(), String> {
        let hold = lock(&self.hold).take_if(|h| h.at == n);
        let wait = |at: Held| {
            if let Some(h) = hold.as_ref().filter(|h| h.held == at) {
                let _ = h.reached.send(());
                h.release
                    .recv_timeout(HANG)
                    .expect("the test releases the write");
            }
        };
        wait(Held::BeforeWrite);
        let out = lock(&self.store)
            .as_mut()
            .ok_or_else(|| "the store is closed".to_string())
            .and_then(|s| {
                s.put_blob(format!("holdout write {n}").as_bytes())
                    .map_err(|e| e.to_string())
            });
        if let Ok(h) = &out {
            lock(&self.written).insert(n, *h);
        }
        wait(Held::AfterWrite);
        if let Some(h) = &hold {
            let _ = h.done.send(());
        }
        out.map(drop)
    }
}

impl Handler for Writer {
    fn ctl(
        &self,
        _: &SessionInfo,
        r: CtlRequest,
        _: Arc<dyn SigningAgent>,
    ) -> Result<Value, ErrorReply> {
        let n = r.args["n"].as_u64().expect("the number of a write");
        self.write(n)
            .map(|()| Value::Null)
            .map_err(|e| ErrorReply::new(E_BAD_INPUT, e, "none"))
    }
}

/// A write the daemon's client sent and the writer holds.
struct InFlight {
    release: Sender<()>,
    done: Receiver<()>,
    reply: JoinHandle<Result<Value, ErrorReply>>,
}

/// A real daemon of a project over a [`Writer`], with the test as its host, and one client whose
/// connection stays open, so the daemon runs no project check of its own on its idle tick.
struct OldDaemon {
    rt: Runtime,
    writer: Arc<Writer>,
    handle: DaemonHandle,
    serving: JoinHandle<std::io::Result<ExitReason>>,
    client: Option<Client>,
    /// The numbers of the writes the daemon acknowledged to its client.
    acknowledged: Vec<u64>,
}

impl OldDaemon {
    fn start(project: &Path, start_timeout: Duration) -> OldDaemon {
        let run = RunDir::of_project(project);
        let mut store = Store::open(&store_of(project)).expect("open the writer's store");
        store.set_segment_max(1);
        let writer = Arc::new(Writer {
            store: Mutex::new(Some(store)),
            hold: Mutex::new(None),
            written: Mutex::new(BTreeMap::new()),
        });
        // the start lock a real start makes before its daemon binds, then lets go
        drop(
            StartGuard::try_take(run.rdy_dir())
                .expect("the start lock")
                .expect("a free start lock"),
        );
        let rt = Hosted::rt();
        let handler = Arc::clone(&writer);
        let (handle, serving, client) = rt.block_on(async move {
            let mut config = DaemonConfig::new(run.clone(), "t".to_string());
            config.start_timeout = start_timeout;
            let mut daemon = Daemon::new(config, handler);
            daemon.bind().await.expect("bind the daemon");
            let handle = daemon.handle();
            daemon.readiness().ready();
            let serving = tokio::spawn(daemon.run());
            let hello = Hello {
                mcp_tools: None,
                rdy: PROTO_VERSION,
                version: "t".into(),
                build: rdy_daemon::BUILD.to_string(),
                proto: Proto::Ctl,
                cwd: run.root(),
                project: run.project_id().expect("the project's .rdy"),
            };
            let client = connect_ready(&run, &hello).await;
            (handle, serving, client)
        });
        OldDaemon {
            rt,
            writer,
            handle,
            serving,
            client: Some(client),
            acknowledged: Vec::new(),
        }
    }

    /// Write `n`, acknowledged.
    fn write(&mut self, n: u64) {
        let client = self.client.as_mut().expect("the client is free");
        self.rt
            .block_on(client.ctl("write", json!({"n": n})))
            .unwrap_or_else(|e| panic!("write {n}: {e}"));
        self.acknowledged.push(n);
    }

    /// Write `n`, sent and held at `held`: returns once the writer holds it.
    fn write_held(&mut self, n: u64, held: Held) -> (u64, InFlight) {
        let (reached, at) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let (done, ended) = mpsc::channel();
        *lock(&self.writer.hold) = Some(Hold {
            at: n,
            held,
            reached,
            release: released,
            done,
        });
        let mut client = self.client.take().expect("the client is free");
        let reply = self
            .rt
            .spawn(async move { client.ctl("write", json!({"n": n})).await });
        at.recv_timeout(HANG).expect("the writer holds the write");
        (
            n,
            InFlight {
                release,
                done: ended,
                reply,
            },
        )
    }

    /// Lets the held write go and waits for its end. True when the daemon acknowledged it.
    fn release(&mut self, (n, write): (u64, InFlight)) -> bool {
        write.release.send(()).expect("the writer waits");
        write.done.recv_timeout(HANG).expect("the held write ends");
        let acknowledged = self
            .rt
            .block_on(write.reply)
            .expect("the client's task")
            .is_ok();
        if acknowledged {
            self.acknowledged.push(n);
        }
        acknowledged
    }

    /// The host's end, as `rdy serve` does it: the daemon has returned, the writer closes its
    /// store, and then the host says the drain has ended. Why the daemon stopped.
    fn end(&mut self) -> ExitReason {
        self.client = None;
        let serving = &mut self.serving;
        let reason = self
            .rt
            .block_on(async move { tokio::time::timeout(HANG, serving).await })
            .expect("the daemon returns")
            .expect("the daemon's task")
            .expect("the daemon's run");
        drop(lock(&self.writer.store).take());
        self.handle.drained();
        reason
    }
}

/// The end of a round of an [`OldDaemon`] whose store moved to `aside` (`moved` is false where
/// the system refused that move), after the loads that asked while the old writer lived came to
/// `asked`: its write in flight goes, the daemon ends, and a load goes ahead. The error says how
/// the round broke the invariant.
fn end_of_round(
    project: &Project,
    mut daemon: OldDaemon,
    in_flight: Option<(u64, InFlight)>,
    aside: &Path,
    moved: bool,
    asked: Asked,
) -> Result<(), String> {
    let root = project.dir.path();
    let store = store_of(root);
    let placed = files(&store);
    let acknowledged = in_flight.map(|write| daemon.release(write));
    if !moved {
        // no check saw a move, so nothing else ends the daemon
        daemon.handle.stop();
    }
    let blocked = match asked {
        Asked::Broke(why) => {
            let wrote = changed(&placed, &files(&store));
            daemon.end();
            return Err(format!(
                "{why}; the write in flight was then acknowledged: {acknowledged:?}; files of \
                 the project's store that it changed: {wrote:?}"
            ));
        }
        Asked::Blocked(load) => Some(load),
        Asked::Busy => None,
    };
    daemon.end();
    if !moved {
        std::fs::rename(&store, aside).expect("move the store aside after the daemon");
    }
    load_after(&project.dump, root, blocked)?;
    let new = Store::open(&store).expect("open the loaded store");
    let old = Store::open(aside).expect("open the store set aside");
    let written = lock(&daemon.writer.written).clone();
    for (n, h) in &written {
        if holds(&new, h) {
            return Err(format!("the loaded store holds the old writer's write {n}"));
        }
    }
    for n in &daemon.acknowledged {
        if !written.get(n).is_some_and(|h| holds(&old, h)) {
            return Err(format!(
                "the old writer's acknowledged write {n} is not in its store"
            ));
        }
    }
    Ok(())
}

/// Where a round moves the store of the project at `root`: beside `.rdy`, outside it.
fn aside_of(root: &Path) -> PathBuf {
    root.join("store-aside")
}

/// When the project check comes, against the writer's writes.
#[derive(Clone, Copy, Debug)]
enum Moment {
    /// With no write in flight, the writer's store open.
    BetweenWrites,
    DuringAWrite(Held),
}

/// Which of the check and the first load comes first, once the store has moved.
#[derive(Clone, Copy, Debug)]
enum Order {
    CheckThenLoad,
    LoadThenCheck,
    Together,
}

/// While a daemon's writer commits batches, a project check at any moment never lets a load swap
/// the store under it: until the daemon's host says its drain has ended, each load fails busy or
/// waits, and the load that then goes ahead holds nothing of that writer.
#[test]
fn hold_lock_project_check_never_frees_a_live_writer() {
    const NAME: &str = "hold_lock_project_check_never_frees_a_live_writer";
    let mut rng = holdout::scenario(NAME);
    let moments = [
        Moment::BetweenWrites,
        Moment::DuringAWrite(Held::BeforeWrite),
        Moment::DuringAWrite(Held::AfterWrite),
    ];
    let orders = [Order::CheckThenLoad, Order::LoadThenCheck, Order::Together];
    let rounds: Vec<(Moment, Order)> = moments
        .iter()
        .flat_map(|m| orders.iter().map(|o| (*m, *o)))
        .collect();
    let mut broken = Vec::new();
    for (moment, order) in shuffled(&mut rng, &rounds) {
        let before = rng.below(5) as u64;
        let wait = *rng.pick(&[Duration::ZERO, DEFAULT_START_TIMEOUT]);
        let loads = 1 + rng.below(3);
        let round = format!(
            "{moment:?}, {order:?}, {before} writes first, start timeout {wait:?}, {loads} loads"
        );
        let project = Project::new();
        let root = project.dir.path();
        let mut daemon = OldDaemon::start(root, wait);
        for n in 0..before {
            daemon.write(n);
        }
        let in_flight = match moment {
            Moment::BetweenWrites => None,
            Moment::DuringAWrite(held) => Some(daemon.write_held(before, held)),
        };
        let aside = aside_of(root);
        let moved = move_aside_under_daemon(&store_of(root), &aside);
        let check = |handle: &DaemonHandle| assert_eq!(handle.check_project(), moved, "{round}");
        let ask_for = |first, count| ask(&project.dump, root, busy_code(moved), first, count);
        let asked = match order {
            Order::CheckThenLoad => {
                check(&daemon.handle);
                ask_for(None, loads)
            }
            Order::LoadThenCheck => {
                // the first load asks before the daemon has seen the move
                let early = ask_for(None, 1);
                check(&daemon.handle);
                match early {
                    Asked::Busy => ask_for(None, loads),
                    other => other,
                }
            }
            Order::Together => {
                let go = Arc::new(Barrier::new(2));
                let checking = {
                    let (handle, go) = (daemon.handle.clone(), Arc::clone(&go));
                    std::thread::spawn(move || {
                        go.wait();
                        handle.check_project()
                    })
                };
                go.wait();
                let load = start_load(&project.dump, root);
                assert_eq!(checking.join().expect("the check"), moved, "{round}");
                ask_for(Some(load), loads)
            }
        };
        if let Err(why) = end_of_round(&project, daemon, in_flight, &aside, moved, asked) {
            broken.push(format!("{round}: {why}"));
        }
    }
    assert!(broken.is_empty(), "{NAME}:\n{}", broken.join("\n"));
}

/// How an ordinary stop and the move of the store meet.
#[derive(Clone, Copy, Debug)]
enum Stop {
    /// The stop starts a drain, and the store moves during it.
    ThenMove,
    /// The store moved and nothing has seen it yet when the stop comes.
    AfterMove,
    /// A project check has started its drain over the moved store when the stop comes.
    AfterCheck,
}

/// An ordinary stop of a daemon with a write in flight never lets a moved-aside store be replaced
/// while that old writer can still acknowledge: whether the stop's own drain or a project check's
/// is under way, each load fails busy or waits.
#[test]
fn hold_lock_stop_during_drain_keeps_exclusion() {
    const NAME: &str = "hold_lock_stop_during_drain_keeps_exclusion";
    let mut rng = holdout::scenario(NAME);
    let rounds: Vec<(Stop, Held)> = [Stop::ThenMove, Stop::AfterMove, Stop::AfterCheck]
        .iter()
        .flat_map(|s| [Held::BeforeWrite, Held::AfterWrite].map(|h| (*s, h)))
        .collect();
    let mut broken = Vec::new();
    for (stop, held) in shuffled(&mut rng, &rounds) {
        let before = rng.below(5) as u64;
        let loads = 1 + rng.below(3);
        let round = format!("{stop:?}, held {held:?}, {before} writes first, {loads} loads");
        let project = Project::new();
        let root = project.dir.path();
        let mut daemon = OldDaemon::start(root, DEFAULT_START_TIMEOUT);
        for n in 0..before {
            daemon.write(n);
        }
        let in_flight = daemon.write_held(before, held);
        let aside = aside_of(root);
        let store = store_of(root);
        let moved = match stop {
            Stop::ThenMove => {
                daemon.handle.stop();
                move_aside_under_daemon(&store, &aside)
            }
            Stop::AfterMove => {
                let moved = move_aside_under_daemon(&store, &aside);
                daemon.handle.stop();
                moved
            }
            Stop::AfterCheck => {
                let moved = move_aside_under_daemon(&store, &aside);
                assert_eq!(daemon.handle.check_project(), moved, "{round}");
                daemon.handle.stop();
                moved
            }
        };
        let asked = ask(&project.dump, root, busy_code(moved), None, loads);
        let out = end_of_round(&project, daemon, Some(in_flight), &aside, moved, asked);
        if let Err(why) = out {
            broken.push(format!("{round}: {why}"));
        }
    }
    assert!(broken.is_empty(), "{NAME}:\n{}", broken.join("\n"));
}

/// What happens to the `.rdy` of a project under its writer.
#[derive(Clone, Copy, Debug)]
enum Loss {
    /// Removed, as `rm -rf .rdy` does.
    Removed,
    /// Replaced by a fresh directory, as a restore from a copy does.
    Replaced,
}

/// Whether the daemon has run its project check when the first load asks.
#[derive(Clone, Copy, Debug)]
enum Told {
    LoadFirst,
    CheckFirst,
}

/// One round of [`hold_lock_removed_rdy_dir_blocks_a_load`]. The writer is the real host: a client
/// whose writes it acknowledged, and then a write in flight on its writer thread.
fn lost_rdy_round(loss: Loss, told: Told, before: usize, loads: usize) -> Result<(), String> {
    let Project {
        dir,
        dump,
        _scratch,
    } = Project::new();
    let mut host = Hosted::start_in(dir);
    let root = host.dir.path().to_path_buf();
    let store = store_of(&root);
    let handle = host.run.as_ref().expect("the host runs").handle();
    let shared = Arc::clone(host.run.as_ref().expect("the host runs").shared());
    // every write of the host starts a new segment, so that each one opens a file by the
    // store's path
    shared
        .writer
        .run(Box::new(|r| {
            r.store_mut().set_segment_max(1);
            Ok(Value::Null)
        }))
        .expect("the host's writer");
    let rt = Hosted::rt();
    let mut client = rt.block_on(host.client(None, None));
    for n in 0..before {
        rt.block_on(client.ctl("new_doc", json!({"path": format!("d{n}"), "view": null})))
            .unwrap_or_else(|e| panic!("write {n}: {e}"));
    }
    let (reached, at) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let late = Arc::new(Mutex::new(None));
    let write = {
        let (shared, late) = (Arc::clone(&shared), Arc::clone(&late));
        std::thread::spawn(move || {
            shared.writer.run(Box::new(move |r| {
                let _ = reached.send(());
                released
                    .recv_timeout(HANG)
                    .expect("the test releases the write");
                *lock(&late) = Some(r.store_mut().put_blob(b"holdout late write")?);
                Ok(Value::Null)
            }))
        })
    };
    at.recv_timeout(HANG).expect("the writer holds the write");

    match loss {
        Loss::Removed => remove_dir_all_retrying(&root.join(".rdy")),
        Loss::Replaced => replace_rdy_dir(&root),
    }
    if matches!(told, Told::CheckFirst) {
        assert!(handle.check_project(), "the check sees the loss");
    }
    let asked = ask(&dump, &root, E_LOCKED, None, loads);
    let placed = files(&store);
    release.send(()).expect("the writer waits");
    let acknowledged = write.join().expect("the write's thread").is_ok();
    let (blocked, broke) = match asked {
        Asked::Broke(why) => {
            // the writer's client asks for one more write
            let next = rt
                .block_on(client.ctl("new_doc", json!({"path": "after", "view": null})))
                .is_ok();
            let wrote = changed(&placed, &files(&store));
            let why = format!(
                "{why}; the write in flight was then acknowledged: {acknowledged}, a next write \
                 of its client: {next}; files of the project's store that they changed: {wrote:?}"
            );
            (None, Some(why))
        }
        Asked::Blocked(load) => (Some(load), None),
        Asked::Busy => (None, None),
    };
    // the host ends by its project check, and so writes nothing more to the store
    drop(client);
    handle.check_project();
    let reason = host.run.take().expect("the host runs").wait();
    assert!(
        matches!(reason, Ok(ExitReason::ProjectGone)),
        "the host's end: {reason:?}"
    );
    if let Some(why) = broke {
        return Err(why);
    }
    load_after(&dump, &root, blocked)?;
    let new = Store::open(&store).expect("open the loaded store");
    if lock(&late).is_some_and(|h| holds(&new, &h)) {
        return Err("the loaded store holds the old writer's late write".to_string());
    }
    Ok(())
}

/// With the `.rdy` of a project removed or replaced while its writer lives, a concurrent load
/// blocks or fails busy, whether or not the daemon has seen the loss, and no segment is written
/// across stores.
#[test]
fn hold_lock_removed_rdy_dir_blocks_a_load() {
    const NAME: &str = "hold_lock_removed_rdy_dir_blocks_a_load";
    let mut rng = holdout::scenario(NAME);
    let rounds: Vec<(Loss, Told)> = [Loss::Removed, Loss::Replaced]
        .iter()
        .flat_map(|l| [Told::LoadFirst, Told::CheckFirst].map(|t| (*l, t)))
        .collect();
    let mut broken = Vec::new();
    for (loss, told) in shuffled(&mut rng, &rounds) {
        let before = rng.below(4);
        let loads = 1 + rng.below(3);
        let round = format!("{loss:?}, {told:?}, {before} writes first, {loads} loads");
        if let Err(why) = lost_rdy_round(loss, told, before, loads) {
            broken.push(format!("{round}: {why}"));
        }
    }
    assert!(broken.is_empty(), "{NAME}:\n{}", broken.join("\n"));
}
