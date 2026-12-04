//! Holdout Family 1: crash and journal recovery. A crash or a failed sync never authorizes a
//! destructive act before durability, loses an acknowledged boundary, or bricks recovery.
//!
//! Each scenario states one invariant and draws its sizes, orders and kill points from its seed.
//! Where the points are few, it visits every one of them in a drawn order, so its answer does not
//! depend on the luck of a draw. A killed process is this test binary again, running one scenario
//! with a variable that makes it the child.
use rdy_engine::follower::{self, FollowerCore};
use rdy_engine::load::{
    PlaceFault, PlaceStep, fail_next_placement_for_tests, load, with_placement_hook_for_tests,
};
use rdy_engine::redaction::RedactInput;
use rdy_engine::{
    E_LOCKED, E_REDACTION_CORRUPT, Rdy, RdyError, Session, SessionKind, WriteRequest,
};
use rdy_model::{
    Block, BlockId, Change, ChangeLinks, Hash, Op, Provenance, RepoId, Role, SnapshotDelta,
};
use rdy_qa::fixtures::{libtest_name, version_of};
use rdy_qa::holdout::{self, Rng};
use rdy_qa::snapshot_delta_fixture::{Chain, Recipe, Step};
use rdy_store::dedup::{self, MapEvent};
use rdy_store::follower::{FollowStep, on_follow_step};
use rdy_store::index::Index;
use rdy_store::pio;
use rdy_store::segment::CrashPoint;
use rdy_store::start_lock::StartGuard;
use rdy_store::{Store, StoreError, codec, kinds};
use serde_json::json;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::rc::Rc;

/// The bytes of a frame header: the payload length, the kind and the hash.
const FRAME_HEADER: usize = 4 + 1 + 32;
/// The fix of a follower that cannot open its log after a removal.
const SEED_A_NEW_FOLLOWER: &str = "seed a new follower from a full dump of the source store";

// ---- shared helpers ----

/// `items` in a drawn order.
fn shuffled<T>(rng: &mut Rng, mut items: Vec<T>) -> Vec<T> {
    for i in (1..items.len()).rev() {
        items.swap(i, rng.below(i + 1));
    }
    items
}

/// `n` bytes of drawn text that repeats no block of the file system.
fn text(rng: &mut Rng, n: usize) -> String {
    (0..n)
        .map(|_| char::from(b'a' + (rng.next_u64() >> 32) as u8 % 26))
        .collect()
}

/// This test binary again, running the one scenario `name`.
fn child(name: &str) -> Command {
    let mut c = Command::new(std::env::current_exe().expect("this test binary"));
    c.args([libtest_name(module_path!(), name).as_str(), "--exact"])
        .args(["--nocapture", "--test-threads", "1"]);
    c
}

/// Appends `line` to the file a child reports in, before it may die.
fn report(to: &Path, line: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(to)
        .expect("the child's report");
    writeln!(f, "{line}").expect("the child's report");
}

/// The lines a child reported.
fn reported(from: &Path) -> Vec<String> {
    std::fs::read_to_string(from)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Every segment file of the store at `store`, by name.
fn segments(store: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(store.join("segments"))
        .expect("the segments")
        .map(|e| {
            let p = e.expect("a segment entry").path();
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&p).expect("a segment"),
            )
        })
        .collect()
}

fn store_of(project: &Path) -> PathBuf {
    project.join(".rdy").join("store")
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn session(role: Role) -> Session {
    Session {
        actor: "human:founder".into(),
        run: None,
        role,
        kind: SessionKind::Human,
    }
}

/// Lands one page with the paragraph `body`, and returns the paragraph's block id.
fn land(r: &mut Rdy, n: usize, body: &str) -> String {
    let ops = json!([
        {"op": "create", "type": "doc", "id": "$d", "fields": {"name": format!("d{n}"), "title": "A", "doc_type": "page"}},
        {"op": "create", "type": "prose", "id": "$p", "parent": "$d", "body": body}
    ]);
    let written = r
        .write(
            &session(Role::Writer),
            WriteRequest {
                view: "work".into(),
                ops: serde_json::from_value(ops).unwrap(),
                justification: None,
                message: String::new(),
            },
        )
        .expect("a write");
    let p = r
        .propose(&session(Role::Writer), "work", "T", Some("test summary"))
        .expect("a proposal");
    r.land(&session(Role::Approver), &p.id).expect("a landing");
    written.created["$p"].clone()
}

// ---- a failed span map sync ----

/// What a store did to the span map and to the disk, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ev {
    Session(&'static str),
    SyncFailed,
    SyncPassed,
    Punch { offset: u64, len: u64 },
}

/// The observers of one session on this thread; dropping it removes them.
struct Observers;

impl Observers {
    /// Records every span map sync and every punch call into `log`; with `fail`, each sync fails.
    fn new(log: &Rc<RefCell<Vec<Ev>>>, fail: bool) -> Observers {
        let syncs = Rc::clone(log);
        dedup::on_map_event(Some(Box::new(move |e: &MapEvent| {
            if *e != MapEvent::Sync {
                return Ok(());
            }
            if fail {
                syncs.borrow_mut().push(Ev::SyncFailed);
                return Err(std::io::Error::other("injected span map sync failure"));
            }
            syncs.borrow_mut().push(Ev::SyncPassed);
            Ok(())
        })));
        let punches = Rc::clone(log);
        pio::on_punch(Some(Box::new(move |offset, len| {
            punches.borrow_mut().push(Ev::Punch { offset, len });
            None
        })));
        Observers
    }
}

impl Drop for Observers {
    fn drop(&mut self) {
        dedup::on_map_event(None);
        pio::on_punch(None);
    }
}

/// Commits one change that creates block number `n` with a drawn body, so the change holds a
/// second copy of the block's bytes for a compact to map.
fn commit_big(s: &mut Store, rng: &mut Rng, n: usize) -> Hash {
    let len = 24_000 + rng.below(40_000);
    let block = Block {
        id: BlockId::parse(&format!("b-{n:05}")).unwrap(),
        block_type: "claim".into(),
        parent: None,
        order: "V".into(),
        fields: BTreeMap::new(),
        body: text(rng, len),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    };
    s.commit_to_view(
        "work",
        Change {
            view: "work".into(),
            ops: vec![Op::Create { block }],
            deps: vec![],
            provenance: Provenance {
                actor: "agent:w".into(),
                run: Some("w1".into()),
                role: Role::Writer,
                at_ms: 10,
            },
            justification: None,
            message: String::new(),
            links: ChangeLinks::default(),
            read_identity: None,
        },
    )
    .expect("a commit")
}

/// The punches of `log` that ran after a failed sync and before a later sync passed.
fn unauthorized_punches(log: &[Ev]) -> usize {
    let mut unsynced = false;
    log.iter()
        .filter(|e| match e {
            Ev::SyncFailed => {
                unsynced = true;
                false
            }
            Ev::SyncPassed => {
                unsynced = false;
                false
            }
            Ev::Punch { .. } => unsynced,
            Ev::Session(_) => false,
        })
        .count()
}

/// The invariant: after a span map sync fails, no punch runs, in that process or after a reopen,
/// until a later span map sync passes. A sync counts when the store announces it
/// (`MapEvent::Sync`).
#[test]
fn hold_crash_failed_map_sync_never_authorizes_a_punch() {
    const NAME: &str = "hold_crash_failed_map_sync_never_authorizes_a_punch";
    let mut rng = holdout::scenario(NAME);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let mut s = Store::create(&path).unwrap();
    let blocks = 1 + rng.below(3);
    let mut changes: Vec<Hash> = (1..=blocks)
        .map(|n| commit_big(&mut s, &mut rng, n))
        .collect();
    let mut want: Vec<Change> = changes.iter().map(|c| s.change(c).unwrap()).collect();
    s.close().unwrap();

    let log = Rc::new(RefCell::new(Vec::new()));
    let failed_sessions = 1 + rng.below(3);
    for n in 0..failed_sessions {
        let _watch = Observers::new(&log, true);
        log.borrow_mut().push(Ev::Session("every sync fails"));
        let s = Store::open(&path).unwrap();
        let out = s.compact(false);
        if n == 0 {
            assert!(out.is_err(), "the compact passed its failed sync");
            assert!(log.borrow().contains(&Ev::SyncFailed), "{:?}", log.borrow());
        }
        if rng.below(2) == 0 {
            s.close().unwrap();
        }
    }

    // the reopen, with nothing new to map: whatever it punches rests on the failed sync, unless
    // a sync passes first
    {
        let _watch = Observers::new(&log, false);
        log.borrow_mut().push(Ev::Session("reopen, nothing new"));
        let s = Store::open(&path).unwrap();
        if rng.below(2) == 0 {
            s.compact(true).expect("a dry run");
        }
        for (c, w) in changes.iter().zip(&want) {
            assert_eq!(&s.change(c).unwrap(), w);
        }
        s.compact(false).expect("a compact after the reopen");
        s.close().unwrap();
    }
    // then new content: a sync passes and the disk space comes back, so the monitor saw both
    {
        let _watch = Observers::new(&log, false);
        log.borrow_mut().push(Ev::Session("new content"));
        let mut s = Store::open(&path).unwrap();
        let c = commit_big(&mut s, &mut rng, blocks + 1);
        changes.push(c);
        want.push(s.change(&c).unwrap());
        s.compact(false).expect("a compact of new content");
        for (c, w) in changes.iter().zip(&want) {
            assert_eq!(&s.change(c).unwrap(), w);
        }
        s.check_objects().expect("the store checks");
        s.close().unwrap();
    }
    let log = log.borrow();
    assert!(log.contains(&Ev::SyncPassed), "no sync passed: {log:?}");
    assert!(
        log.iter().any(|e| matches!(e, Ev::Punch { .. })),
        "nothing was punched: {log:?}"
    );
    let early = unauthorized_punches(&log);
    assert_eq!(
        early, 0,
        "{early} punches ran after a failed span map sync with no later sync before them \
         ({blocks} blocks, {failed_sessions} failed sessions): {log:?}"
    );
}

// ---- a follower killed inside an increment ----

const FOLLOW_DIR: &str = "RDY_HOLDOUT_FOLLOW_DIR";
const FOLLOW_INC: &str = "RDY_HOLDOUT_FOLLOW_INC";
const FOLLOW_KILL: &str = "RDY_HOLDOUT_FOLLOW_KILL";
const FOLLOW_OUT: &str = "RDY_HOLDOUT_FOLLOW_OUT";

/// The child: follows the increment, reports each step it reaches, and dies at step number
/// `FOLLOW_KILL` (0: at none).
fn follow_child(dir: &Path) {
    let var = |name: &str| std::env::var(name).expect(name);
    let inc = PathBuf::from(var(FOLLOW_INC));
    let out = PathBuf::from(var(FOLLOW_OUT));
    let kill: usize = var(FOLLOW_KILL).parse().unwrap();
    let mut core = FollowerCore::open(dir).expect("the follower opens");
    let mut reached = 0usize;
    on_follow_step(Some(Box::new(move |step: FollowStep| {
        reached += 1;
        report(&out, &format!("{reached} {step:?}"));
        if reached == kill {
            std::process::abort();
        }
    })));
    core.follow(&inc).expect("the follow");
}

fn run_follow(name: &str, dir: &Path, inc: &Path, kill: usize) -> (ExitStatus, Vec<String>) {
    let out = dir.with_extension("steps");
    let status = child(name)
        .env(FOLLOW_DIR, dir)
        .env(FOLLOW_INC, inc)
        .env(FOLLOW_KILL, kill.to_string())
        .env(FOLLOW_OUT, &out)
        .status()
        .expect("the follow child");
    (status, reported(&out))
}

/// The follower's log is the source's; only a quarantined copy of torn bytes is extra.
fn assert_follows(follower: &Path, source: &Path, what: &str) {
    let (got, want) = (segments(&store_of(follower)), segments(&store_of(source)));
    for (name, bytes) in &want {
        assert!(got.get(name) == Some(bytes), "{what}: {name} differs");
    }
    for name in got.keys().filter(|n| !want.contains_key(*n)) {
        assert!(name.contains(".torn-"), "{what}: {name}");
    }
}

/// The invariant: a follower killed at any step of a follow, inside an increment that holds both
/// a payload and its removal, reopens and finishes the increment; or it refuses with the
/// documented redaction error, keeps its log, and a follower seeded from a fresh full dump of the
/// source takes its place and keeps following.
#[test]
fn hold_crash_follower_kill_inside_an_increment_reopens() {
    const NAME: &str = "hold_crash_follower_kill_inside_an_increment_reopens";
    if let Some(dir) = std::env::var_os(FOLLOW_DIR) {
        return follow_child(Path::new(&dir));
    }
    let mut rng = holdout::scenario(NAME);
    let d = tempfile::tempdir().unwrap();
    let source = d.path().join("source");
    let mut r = Rdy::init(&source, "rdy-standard").unwrap();
    let mut pages = 0;
    let mut others = |r: &mut Rdy, rng: &mut Rng, least: usize| {
        for _ in 0..least + rng.below(2) {
            pages += 1;
            let n = 20 + rng.below(200);
            land(r, pages, &text(rng, n));
        }
    };
    others(&mut r, &mut rng, 1);
    let full = d.path().join("full.rdydump");
    r.read().dump(&full).unwrap();
    // the increment: a payload's batch, and later the batch that removes it
    others(&mut r, &mut rng, 0);
    let secret = format!("heron secret {}", text(&mut rng, 40));
    let block = land(&mut r, 100, &secret);
    let version = version_of(&r, &rdy_engine::Scope::Canon, &block);
    others(&mut r, &mut rng, 0);
    let requester = session(Role::Writer);
    r.redact_in(
        &requester,
        "rq",
        RedactInput {
            targets: vec![format!("{block}@{version}")],
            reason_class: "personal".into(),
            reason: "the term names a person".into(),
            dry_run: false,
        },
    )
    .unwrap();
    let p = r
        .propose(&requester, "rq", "rq", Some("Removes it."))
        .unwrap();
    r.land(&session(Role::Approver), &p.id).unwrap();
    others(&mut r, &mut rng, 0);
    std::fs::write(source.join(".rdyignore"), "*.draft.yaml\n").unwrap();
    let inc = d.path().join("both.rdydump");
    r.read().dump_after_file(&full, &inc).unwrap();
    // what a host seeds from after a refusal, and what the source does next
    let fresh = d.path().join("fresh.rdydump");
    r.read().dump(&fresh).unwrap();
    r.close().unwrap();

    let whole = d.path().join("whole");
    follower::seed(&full, &whole).unwrap();
    let (status, steps) = run_follow(NAME, &whole, &inc, 0);
    assert!(status.success(), "the follow with no kill: {steps:?}");
    assert!(steps.len() > 3, "the increment holds steps: {steps:?}");
    assert_follows(&whole, &source, "the follow with no kill");

    let mut r = Rdy::open(&source).unwrap();
    land(&mut r, 200, "after the fresh dump");
    let next = d.path().join("next.rdydump");
    r.read().dump_after_file(&fresh, &next).unwrap();
    r.close().unwrap();
    let source_now = d.path().join("source-at-the-increment");
    copy_tree(&whole, &source_now);

    let kills = shuffled(&mut rng, (1..=steps.len()).collect());
    let mut refused = Vec::new();
    for kill in kills {
        let what = format!("killed at step {}", steps[kill - 1]);
        let dir = d.path().join(format!("f{kill}"));
        follower::seed(&full, &dir).unwrap();
        let (status, seen) = run_follow(NAME, &dir, &inc, kill);
        assert!(!status.success(), "{what}: the child lived");
        assert_eq!(seen, steps[..kill], "{what}: the child died elsewhere");
        let before = segments(&store_of(&dir));
        match FollowerCore::open(&dir) {
            Ok(mut core) => {
                core.follow(&inc)
                    .unwrap_or_else(|e| panic!("{what}: it reopens but cannot finish: {e:?}"));
                core.fsck().unwrap_or_else(|e| panic!("{what}: {e:?}"));
                drop(core);
                assert_follows(&dir, &source_now, &what);
            }
            Err(e) => {
                assert_eq!(e.code, E_REDACTION_CORRUPT, "{what}: {e:?}");
                assert_eq!(e.fix, SEED_A_NEW_FOLLOWER, "{what}: {e:?}");
                assert_eq!(segments(&store_of(&dir)), before, "{what}: the log moved");
                let again = d.path().join(format!("again{kill}"));
                follower::seed(&fresh, &again)
                    .unwrap_or_else(|e| panic!("{what}: the fresh dump does not seed: {e:?}"));
                let mut core = FollowerCore::open(&again)
                    .unwrap_or_else(|e| panic!("{what}: the new follower does not open: {e:?}"));
                core.follow(&next)
                    .unwrap_or_else(|e| panic!("{what}: the new follower stops: {e:?}"));
                core.fsck().unwrap_or_else(|e| panic!("{what}: {e:?}"));
                drop(core);
                assert_follows(&again, &source, &what);
                refused.push(steps[kill - 1].clone());
            }
        }
    }
    refused.sort();
    println!(
        "{NAME}: {} kill points, {} refused with a fresh seed: {refused:?}",
        steps.len(),
        refused.len()
    );
}

// ---- an index rebuilt by revision over a damaged final marker ----

/// The offsets and lengths of the frames of the segment `bytes`, with their logical kinds.
fn frames(bytes: &[u8]) -> Vec<(usize, u8, usize)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        out.push((at, codec::logical_kind(bytes[at + 4]), FRAME_HEADER + len));
        at += FRAME_HEADER + len;
    }
    assert_eq!(at, bytes.len(), "the segment ends at a frame");
    out
}

/// What the open of `store` did to the acknowledged landings `want` (head first): kept them all,
/// or refused by name and left the log as it was.
fn keeps_or_refuses(store: &Path, want: &[Hash]) -> Result<&'static str, String> {
    let before = segments(store);
    match Store::open(store) {
        Ok(s) => {
            let head = s.reader().canon_head().map_err(|e| e.to_string())?;
            let got: Vec<Hash> = match s.reader().landings() {
                Ok(l) => l.into_iter().map(|(h, _)| h).collect(),
                Err(e) => return Err(format!("opened, but canon does not read: {e}")),
            };
            if head != want.first().copied() || got != want {
                return Err(format!(
                    "opened with canon head {head:?} and {} of {} landings (rebuilt: {}, \
                     quarantined: {})",
                    got.len(),
                    want.len(),
                    s.open_report().index_rebuilt,
                    s.open_report().quarantined.len()
                ));
            }
            s.close().map_err(|e| e.to_string())?;
            Ok("kept")
        }
        Err(e) => {
            let named = matches!(
                e,
                StoreError::MissingFrames { .. } | StoreError::RedactionCorrupt { .. }
            ) || e.to_string().contains("damages acknowledged data");
            if !named {
                return Err(format!("refused without naming the damage: {e}"));
            }
            if segments(store) != before {
                return Err(format!("refused ({e}), but changed the log"));
            }
            Ok("refused")
        }
    }
}

fn forget_the_revision(store: &Path) {
    let ix = Index::open(&store.join("index.redb")).expect("the index");
    ix.forget_landed_revision_for_tests().expect("the hook");
}

/// The invariant: an index rebuilt because its revision is old, over a log whose final
/// acknowledged batch marker is damaged, keeps every acknowledged landing and canon's head, or
/// the open refuses by name; and so does the open after it.
#[test]
fn hold_crash_rebuild_keeps_the_acknowledged_boundary() {
    const NAME: &str = "hold_crash_rebuild_keeps_the_acknowledged_boundary";
    let mut rng = holdout::scenario(NAME);
    let d = tempfile::tempdir().unwrap();
    let project = d.path().join("p");
    let mut r = Rdy::init(&project, "rdy-standard").unwrap();
    let pages = 1 + rng.below(4);
    for n in 0..pages {
        let len = 20 + rng.below(300);
        land(&mut r, n, &text(&mut rng, len));
    }
    let want: Vec<Hash> = r
        .store()
        .reader()
        .landings()
        .unwrap()
        .into_iter()
        .map(|(h, _)| h)
        .collect();
    assert!(want.len() >= pages, "{want:?}");
    r.close().unwrap();
    let base = store_of(&project);

    // the final batch is a landing's, and its marker is the log's last frame
    let (name, bytes) = segments(&base).pop_last().expect("a segment");
    let all = frames(&bytes);
    let (marker, kind, size) = *all.last().expect("a frame");
    assert_eq!(kind, kinds::BATCH_COMMIT);
    assert!(
        all[..all.len() - 1]
            .iter()
            .rev()
            .take_while(|f| f.1 != kinds::BATCH_COMMIT)
            .any(|f| f.1 == kinds::LANDING),
        "the final batch lands nothing"
    );

    let case = |label: String| {
        let to = d.path().join(label);
        copy_tree(&base, &to);
        to
    };
    let flip = |store: &Path, at: usize, bit: usize| {
        let file = store.join("segments").join(&name);
        let mut b = std::fs::read(&file).unwrap();
        b[at] ^= 1 << bit;
        std::fs::write(&file, b).unwrap();
    };

    // controls: the rebuild alone keeps everything, and the damage alone is refused or harmless
    let rebuilt = case("rebuild-only".into());
    forget_the_revision(&rebuilt);
    let s = Store::open(&rebuilt).unwrap();
    assert!(s.open_report().index_rebuilt, "the revision rebuilds");
    s.close().unwrap();
    assert_eq!(keeps_or_refuses(&rebuilt, &want), Ok("kept"));

    // drawn bytes of the marker: three of its header and three of its payload
    let mut offsets: Vec<usize> = shuffled(&mut rng, (0..FRAME_HEADER).collect())[..3].to_vec();
    offsets.extend(&shuffled(&mut rng, (FRAME_HEADER..size).collect())[..3]);
    let mut broken = Vec::new();
    for at in shuffled(&mut rng, offsets) {
        let bit = rng.below(8);
        let what = format!("marker byte {at} of {size}, bit {bit}");

        let current = case(format!("current-{at}"));
        flip(&current, marker + at, bit);
        keeps_or_refuses(&current, &want)
            .unwrap_or_else(|e| panic!("control with a current index, {what}: {e}"));

        let old = case(format!("old-{at}"));
        forget_the_revision(&old);
        flip(&old, marker + at, bit);
        for open in ["first open", "second open"] {
            if let Err(e) = keeps_or_refuses(&old, &want) {
                broken.push(format!("{what}, {open}: {e}"));
                break;
            }
        }
    }
    assert!(
        broken.is_empty(),
        "{} of 6 damaged markers lost acknowledged landings after the rebuild ({pages} pages):\n{}",
        broken.len(),
        broken.join("\n")
    );
}

// ---- a failed load beside another writer ----

/// Where a load is made to fail.
#[derive(Clone, Copy, Debug)]
enum FailAt {
    Step(PlaceStep),
    Placement(PlaceFault),
}

/// A blob a writer holds an acknowledgement for, and the load step it wrote at.
type Acked = (String, Hash, Vec<u8>);

/// One try of the other writer: the load step, whether a store stood then, and the code that
/// refused it.
#[derive(Debug)]
struct Try {
    step: PlaceStep,
    stood: bool,
    refused: Option<String>,
}

/// How another writer comes to the project: a direct open, or as a daemon does, under the start
/// lock it takes first.
#[derive(Clone, Copy, Debug)]
enum Entry {
    Direct,
    UnderStart,
}

fn open_as_writer(target: &Path, holder: bool, entry: Entry) -> Result<Rdy, String> {
    let code = |e: RdyError| e.code.to_string();
    match entry {
        Entry::UnderStart if target.join(".rdy").is_dir() => {
            let start = match StartGuard::try_take(&target.join(".rdy")) {
                Ok(Some(start)) => start,
                Ok(None) => return Err(E_LOCKED.to_string()),
                Err(e) => return Err(format!("start lock: {e}")),
            };
            if holder {
                Rdy::open_holder_under_start(target, &start).map_err(code)
            } else {
                Rdy::open_under_start(target, &start).map_err(code)
            }
        }
        _ if holder => Rdy::open_holder(target).map_err(code),
        _ => Rdy::open(target).map_err(code),
    }
}

/// Another writer's one try at `target`: it writes `bytes` as a blob and closes. The blob's hash
/// when the write is acknowledged, else the code that refused the open.
fn try_write(target: &Path, holder: bool, entry: Entry, bytes: &[u8]) -> Result<Hash, String> {
    let mut r = open_as_writer(target, holder, entry)?;
    let hash = r.store_mut().put_blob(bytes).map_err(|e| e.to_string())?;
    r.close().map_err(|e| e.code.to_string())?;
    Ok(hash)
}

fn holds(target: &Path, blob: &Hash, bytes: &[u8]) -> Result<(), String> {
    let s = Store::open(&store_of(target)).map_err(|e| e.to_string())?;
    let got = s.get_blob(blob).map_err(|e| e.to_string())?;
    if got != bytes {
        return Err("the blob reads as other bytes".into());
    }
    s.close().map_err(|e| e.to_string())
}

/// The invariant: a load that fails at any point of its placement never deletes a blob that
/// another writer of the project (a direct open, or a daemon's open under the start lock) was
/// acknowledged for.
#[test]
fn hold_crash_load_rollback_keeps_another_writers_data() {
    const NAME: &str = "hold_crash_load_rollback_keeps_another_writers_data";
    let mut rng = holdout::scenario(NAME);
    let d = tempfile::tempdir().unwrap();

    let project = d.path().join("project");
    let mut r = Rdy::init(&project, "rdy-standard").unwrap();
    for n in 0..1 + rng.below(3) {
        let len = 20 + rng.below(200);
        land(&mut r, n, &text(&mut rng, len));
    }
    let project_dump = d.path().join("project.rdydump");
    r.read().dump(&project_dump).unwrap();
    r.close().unwrap();
    let holder_root = d.path().join("holder");
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&rng.next_u64().to_le_bytes());
    let mut r = Rdy::create_holder(&holder_root, RepoId(id)).unwrap();
    let len = 100 + rng.below(5000);
    r.store_mut()
        .put_blob(text(&mut rng, len).as_bytes())
        .unwrap();
    let holder_dump = d.path().join("holder.rdydump");
    r.read().dump(&holder_dump).unwrap();
    r.close().unwrap();

    let mut cases = Vec::new();
    for holder in [false, true] {
        for at in [
            FailAt::Step(PlaceStep::Closed),
            FailAt::Step(PlaceStep::Renamed),
            FailAt::Step(PlaceStep::Reopened),
            FailAt::Step(PlaceStep::Checked),
            FailAt::Placement(PlaceFault::Rename),
            FailAt::Placement(PlaceFault::SyncAfterRename),
        ] {
            cases.push((holder, at));
        }
    }
    let mut lost = Vec::new();
    for (n, (holder, at)) in shuffled(&mut rng, cases).into_iter().enumerate() {
        let what = format!(
            "{} load failed at {at:?}",
            if holder { "holder" } else { "project" }
        );
        let dump = if holder { &holder_dump } else { &project_dump };
        let target = d.path().join(format!("target-{n}"));
        if rng.below(2) == 0 {
            std::fs::create_dir(&target).unwrap();
        }
        let acked: Rc<RefCell<Vec<Acked>>> = Rc::default();
        let tried: Rc<RefCell<Vec<Try>>> = Rc::default();
        let (to, kept, seen) = (target.clone(), Rc::clone(&acked), Rc::clone(&tried));
        let mut draws = Rng::new(rng.next_u64());
        let hook = move |step: PlaceStep| {
            let entry = *draws.pick(&[Entry::Direct, Entry::UnderStart]);
            let len = 1 + draws.below(20_000);
            let bytes = text(&mut draws, len).into_bytes();
            let stood = store_of(&to).is_dir();
            let out = try_write(&to, holder, entry, &bytes);
            seen.borrow_mut().push(Try {
                step,
                stood,
                refused: out.as_ref().err().cloned(),
            });
            if let Ok(hash) = out {
                kept.borrow_mut()
                    .push((format!("{step:?} ({entry:?})"), hash, bytes));
            }
            match at {
                FailAt::Step(s) if s == step => Err(std::io::Error::other("injected failure")),
                _ => Ok(()),
            }
        };
        if let FailAt::Placement(f) = at {
            fail_next_placement_for_tests(Some(f));
        }
        let out = with_placement_hook_for_tests(hook, || load(dump, &target));
        fail_next_placement_for_tests(None);
        let e = out.err().unwrap_or_else(|| panic!("{what}: it passed"));
        assert!(e.message.contains("injected"), "{what}: {e:?}");

        let tried = tried.borrow();
        assert!(
            tried.iter().any(|t| t.step == PlaceStep::Undone),
            "{what}: the load took nothing back: {tried:?}"
        );
        // where a store stands, only the load's locks may refuse the writer: any other reason
        // would leave its write untried
        for t in tried.iter().filter(|t| t.stood) {
            assert!(
                t.refused.as_deref().is_none_or(|code| code == E_LOCKED),
                "{what}: the writer failed for another reason: {t:?}"
            );
        }
        for (step, hash, bytes) in acked.borrow().iter() {
            if let Err(e) = holds(&target, hash, bytes) {
                lost.push(format!("{what}: the blob acknowledged at {step}: {e}"));
            }
        }

        // the writer works: once a load passes, the same try is acknowledged and kept
        if acked.borrow().is_empty() {
            load(dump, &target).unwrap_or_else(|e| panic!("{what}: a second load: {e:?}"));
            let entry = *rng.pick(&[Entry::Direct, Entry::UnderStart]);
            let bytes = text(&mut rng, 500).into_bytes();
            let blob = try_write(&target, holder, entry, &bytes)
                .unwrap_or_else(|e| panic!("{what}: the writer after a load: {e}"));
            holds(&target, &blob, &bytes).unwrap_or_else(|e| panic!("{what}: {e}"));
        }
    }
    assert!(
        lost.is_empty(),
        "a failed load deleted acknowledged data:\n{}",
        lost.join("\n")
    );
}

// ---- a write with two snapshot deltas, interrupted after its seal ----

const TWIN_STORE: &str = "RDY_HOLDOUT_TWIN_STORE";
const TWIN_ITEMS: &str = "RDY_HOLDOUT_TWIN_ITEMS";
const TWIN_OUT: &str = "RDY_HOLDOUT_TWIN_OUT";

/// The items of one batch.
type Items = Vec<(u8, Vec<u8>)>;

/// The child: writes the staged items, and dies once their batch is sealed and synced, before the
/// index holds it. A write that returns reports what it returned.
fn twin_child(store: &Path) {
    let var = |name: &str| PathBuf::from(std::env::var_os(name).expect(name));
    let items: Items = postcard::from_bytes(&std::fs::read(var(TWIN_ITEMS)).unwrap()).unwrap();
    let out = var(TWIN_OUT);
    let mut s = Store::open(store).expect("the store opens");
    s.crash_at(CrashPoint::AfterSync);
    report(&out, "armed");
    match s.write_guarded_for_tests(items) {
        Ok(_) => report(&out, "returned: ok"),
        Err(e) => report(&out, &format!("returned: {e}")),
    }
}

/// Whether the project reopens to a state `fsck` accepts, or its store refuses by naming the
/// snapshot delta. A decode error is never an answer.
fn accepts_or_refuses(project: &Path) -> Result<&'static str, String> {
    match Store::open(&store_of(project)) {
        Ok(s) => s.close().map_err(|e| format!("the close: {e}"))?,
        Err(e @ StoreError::Decode(_)) => {
            return Err(format!("the reopen is a decode error: {e}"));
        }
        Err(e) if e.to_string().contains("snapshot delta") => return Ok("refused"),
        Err(e) => return Err(format!("the reopen refuses without naming the delta: {e}")),
    }
    let r = Rdy::open(project).map_err(|e| format!("the project does not open: {e:?}"))?;
    let checked = r.fsck().map(drop);
    r.close().map_err(|e| format!("the close: {e:?}"))?;
    checked.map_err(|e| format!("fsck refuses the reopened state: {e:?}"))?;
    Ok("accepted")
}

/// A delta of `step`'s landing that differs from its own, changed as `how` says.
fn twin(rng: &mut Rng, step: &Step, base: Option<Hash>, how: usize) -> SnapshotDelta {
    let other = Hash::of(&rng.next_u64().to_le_bytes());
    let (base, full) = match how {
        0 => (None, step.state),
        1 => (Some(other), step.state),
        2 => (base, other),
        // the same base and full, with no entry set
        _ => (base, step.state),
    };
    SnapshotDelta {
        landing: step.landing,
        base,
        full,
        set: vec![],
        drop: vec![],
    }
}

/// The invariant: a staged write that holds two distinct snapshot deltas of one landing,
/// interrupted after its seal and before the index applies it, leaves a store that reopens to a
/// state `fsck` accepts, or refuses by name; never with a decode error.
#[test]
fn hold_crash_interrupt_after_seal_with_twin_deltas() {
    const NAME: &str = "hold_crash_interrupt_after_seal_with_twin_deltas";
    if let Some(store) = std::env::var_os(TWIN_STORE) {
        return twin_child(Path::new(&store));
    }
    let mut rng = holdout::scenario(NAME);
    let d = tempfile::tempdir().unwrap();
    let held = 1 + rng.below(4);
    let blocks = 3 + rng.below(6);
    let recipe = Recipe {
        blocks,
        landings: held + 1,
        sets: 1 + rng.below(2),
    };
    let mut chain = Chain::new(recipe, true);
    let base = d.path().join("base");
    let mut r = Rdy::init(&base, "rdy-standard").unwrap();
    let mut prev_delta = None;
    for _ in 0..held {
        let step = chain.step().expect("a held landing");
        prev_delta = step.delta;
        r.store_mut().write(step.items).unwrap();
    }
    r.close().unwrap();
    let last = chain.step().expect("the staged landing");
    let own = last.delta.expect("its delta");
    let own_at = last
        .items
        .iter()
        .position(|(_, bytes)| Hash::of(bytes) == own)
        .expect("the delta is in the step");

    let interrupt = |label: &str, items: &Items| -> (PathBuf, bool, Vec<String>) {
        let project = d.path().join(label);
        copy_tree(&base, &project);
        let staged = d.path().join(format!("{label}.items"));
        std::fs::write(&staged, postcard::to_allocvec(items).unwrap()).unwrap();
        let out = d.path().join(format!("{label}.out"));
        let status = child(NAME)
            .env(TWIN_STORE, store_of(&project))
            .env(TWIN_ITEMS, &staged)
            .env(TWIN_OUT, &out)
            .status()
            .expect("the write child");
        (project, !status.success(), reported(&out))
    };

    // control: the same interrupt of the landing with its one delta reopens and checks
    let (project, died, said) = interrupt("control", &last.items);
    assert!(died, "the control child lived: {said:?}");
    assert_eq!(said, ["armed"], "the control child died elsewhere");
    assert_eq!(accepts_or_refuses(&project), Ok("accepted"));

    let mut broken = Vec::new();
    for how in shuffled(&mut rng, vec![0, 1, 2, 3]) {
        let second = twin(&mut rng, &last, prev_delta, how);
        assert_ne!(second.id(), own, "twin {how} is the delta itself");
        let before_own = rng.below(2) == 0;
        let mut items = last.items.clone();
        items.insert(
            own_at + usize::from(!before_own),
            codec::item_new(kinds::SNAPSHOT_DELTA, &second),
        );
        let what = format!(
            "twin {how}, {} the landing's own delta",
            if before_own { "before" } else { "after" }
        );
        let (project, died, said) = interrupt(&format!("twin{how}"), &items);
        if died {
            assert_eq!(said, ["armed"], "{what}: the child died elsewhere");
        } else {
            // refused before the seal: nothing to interrupt
            assert!(
                said.len() == 2 && said[1] != "returned: ok",
                "{what}: both deltas were accepted, or the child failed: {said:?}"
            );
        }
        if let Err(e) = accepts_or_refuses(&project) {
            broken.push(format!("{what}: {e}"));
        }
    }
    assert!(
        broken.is_empty(),
        "{} of 4 interrupted writes with two deltas ({held} held landings, {blocks} blocks):\n{}",
        broken.len(),
        broken.join("\n")
    );
}
