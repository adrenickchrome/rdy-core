//! The guard of the first batch's open-move reuse (D-77GYQ).
//!
//! With nothing logged since open, a batch logs its moves against the store's open-move tables
//! (`transitions::reconcile_moves`), which builds the next state's whole tension and suspect
//! sets. The tables fold the log; they equal those sets only when the log was folded by this
//! rdy build, under this pack, up to the last sealed batch. A private cache file outside the
//! store, `.rdy/run/transition-baseline.json`, says when that holds: after each batch that logs
//! its moves (an empty record included) it is replaced whole with the end of the store's last
//! sealed batch, the hash of that batch's last frame (its batch marker), the effective pack's
//! digest and the rdy build.
//!
//! The first batch after open reuses the tables (the moves around what the batch moves, by a
//! seeded run, checked against the tables) only when the record names the store's last sealed
//! batch, the loaded pack and this build, the state before reads exactly that batch's end, the
//! history is complete, no transition failed since open and the detectors are rdy's own.
//! Anything else (no record, an unreadable one, another process's later write, a crash before
//! the record was replaced, a pack or build change) takes the full reconcile, as before. Either
//! path logs exactly what the full reconcile gives.
//!
//! The record is a cache: it is never synced, and a lost, torn or stale one only costs a full
//! reconcile. Nothing is written into the store, so its format does not change. A write makes no
//! name in the run directory: a daemon's start makes the record's file, empty, with its start lock
//! (`rdy_store::start_lock::StartGuard::make_record_file`), and a write replaces that file's bytes
//! in place, and only while the file stands. So a person's recursive delete of the project never
//! meets a name made after it listed `.rdy/run` (D-122E5 with df3). An empty or torn file reads as
//! no record (a proper prefix of a record is never JSON). The file stays when the daemon stops,
//! so a later process with no daemon keeps the record in it too. An open, a load, an
//! init or a host that embeds rdy makes no record file; with none, the first batch reconciles in
//! full. A step that puts a new store in place (a load, a clone, a follower's seed, an init)
//! empties the record under the start lock before that store stands ([`discard_record`]).

use crate::read_state::ReadState;
use crate::tensions::set::{CarryStep, TensionSet};
use crate::{Rdy, RdyError, transitions};
use rdy_model::Hash;
use rdy_store::pio;
use rdy_store::transition::{Cause, TransitionsV1};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The record's directory under a project's `.rdy`, and its file.
const RECORD_DIR: &str = rdy_store::layout::RUN_DIR;
const RECORD_FILE: &str = rdy_store::layout::TRANSITION_RECORD_FILE;
/// The most bytes of a record that is read; a record past it is no record.
const MAX_RECORD_BYTES: u64 = 1024;
/// The record's format.
const FORMAT: u32 = 1;

/// A pack and its digest, as the record takes it.
pub(crate) type PackDigest = (Arc<rdy_schema::Pack>, Hash);

/// The record's file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: u32,
    /// The end of the store's last sealed batch.
    end_segment: u32,
    end_offset: u64,
    /// The hash of that batch's last frame, its batch marker.
    frame: String,
    /// The effective pack's digest.
    pack: String,
    /// The rdy build ([`crate::BUILD`]).
    build: String,
}

/// The record's path for the project at `root`.
fn record_path(root: &Path) -> PathBuf {
    root.join(".rdy").join(RECORD_DIR).join(RECORD_FILE)
}

/// The record of the project at `root`; None when it is absent, unreadable, past its bound, of
/// another format, or not a record.
fn read_record(root: &Path) -> Option<Record> {
    let file = pio::open_no_follow(OpenOptions::new().read(true), &record_path(root)).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return None;
    }
    serde_json::from_slice::<Record>(&bytes)
        .ok()
        .filter(|r| r.format == FORMAT)
}

/// Replaces the record of the project at `root`: the bytes of the record file that stands,
/// truncated and written in place. It makes no name: no file, no temporary file, no rename. A
/// daemon's start made the file (`StartGuard::make_record_file`); with none there (a delete
/// removed it, or an init, a load or a host that embeds rdy made the run state) nothing is
/// written. Not synced, and not atomic: a reader that meets the write part way reads an empty or
/// torn file, which is no record and costs a full reconcile, never a wrong one. Only while the
/// project stands as a running daemon keeps it (D-122E5 with df3); a delete that lists the run
/// directory after this check finds the file's name there already. Nothing written is no error.
fn write_record(root: &Path, record: &Record) -> io::Result<()> {
    let path = record_path(root);
    let bytes = serde_json::to_vec(record)?;
    hold_before_write(root, RecordWritePoint::BeforeCheck);
    if !project_stands(root) || !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
        return Ok(());
    }
    hold_before_write(root, RecordWritePoint::BeforeOpen);
    injected_fault(root)?;
    let mut file = match pio::open_no_follow(OpenOptions::new().write(true).truncate(true), &path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    file.write_all(&bytes)
}

/// Whether the project at `root` stands as a running daemon keeps it: its store and the store's
/// lock, and its run directory with the start lock in it (that file stays once it stands). A
/// delete takes one of them away before it can remove the run directory.
fn project_stands(root: &Path) -> bool {
    let rdy = root.join(".rdy");
    let store = rdy.join(rdy_store::layout::STORE_DIR);
    let is = |p: &Path, dir: bool| {
        std::fs::symlink_metadata(p).is_ok_and(|m| if dir { m.is_dir() } else { m.is_file() })
    };
    let run = rdy.join(RECORD_DIR);
    is(&store, true)
        && is(&store.join("lock"), false)
        && is(&run, true)
        && is(&run.join(rdy_store::layout::START_LOCK_FILE), false)
}

/// A point of a record write where a test may hold it ([`hold_record_write_at`]).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecordWritePoint {
    /// Before the write checks the project and its record file.
    BeforeCheck,
    /// After that check passed, before the write opens the file.
    BeforeOpen,
}

/// Test hook: a pause in the record's write, by project root and point (see
/// [`hold_record_write_at`]).
static HOLDS: Mutex<BTreeMap<(PathBuf, RecordWritePoint), RecordHold>> =
    Mutex::new(BTreeMap::new());

/// One held write: `reached` gets a message when the write reaches the pause, which lasts until
/// `release` gets one (or its sender is dropped).
struct RecordHold {
    reached: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

/// Test hook: the next record write of the project at `root` stops before it checks the
/// project and its file. The first channel hears when it stops; a send on (or a drop of) the
/// second lets it go on.
#[doc(hidden)]
pub fn hold_record_write(
    root: &Path,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    hold_record_write_at(root, RecordWritePoint::BeforeCheck)
}

/// Test hook: as [`hold_record_write`], at `point` of the next record write that reaches it.
#[doc(hidden)]
pub fn hold_record_write_at(
    root: &Path,
    point: RecordWritePoint,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (reached_tx, reached) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    HOLDS.lock().unwrap_or_else(|e| e.into_inner()).insert(
        (hold_key(root), point),
        RecordHold {
            reached: reached_tx,
            release: release_rx,
        },
    );
    (reached, release)
}

/// A project's key in [`HOLDS`] and [`FAULTS`]: its canonical root, so a test names it by any
/// path.
fn hold_key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn hold_before_write(root: &Path, point: RecordWritePoint) {
    let hold = {
        let mut holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
        if holds.is_empty() {
            return;
        }
        holds.remove(&(hold_key(root), point))
    };
    if let Some(h) = hold {
        let _ = h.reached.send(());
        let _ = h.release.recv();
    }
}

/// Test hook: the projects whose next record write fails ([`fail_next_record_write_for_tests`]).
static FAULTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Test hook: the next record write of the project at `root` that passes its check fails with an
/// injected i/o error before it opens the file, as a write the system refuses does.
#[doc(hidden)]
pub fn fail_next_record_write_for_tests(root: &Path) {
    FAULTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(hold_key(root));
}

/// The injected failure of this record write, if one is armed for `root` (it disarms).
fn injected_fault(root: &Path) -> io::Result<()> {
    let mut faults = FAULTS.lock().unwrap_or_else(|e| e.into_inner());
    if faults.is_empty() {
        return Ok(());
    }
    let key = hold_key(root);
    match faults.iter().position(|k| *k == key) {
        Some(i) => {
            faults.swap_remove(i);
            Err(io::Error::other("injected record write failure"))
        }
        None => Ok(()),
    }
}

/// Empties the record of the project whose `.rdy` directory is `rdy_dir` before a new store takes
/// its place there (a load, a clone, a follower's seed, an init): a record left from the store
/// that stood before may name an end and a last frame that the new store's last batch has too
/// (the same dump loaded again), and it says nothing about how the new store folds. The caller
/// holds the project's start lock, so no start makes the file meanwhile, and calls this before
/// the new store stands, so no batch of the new store reads the old record.
///
/// The file's bytes are truncated in place; a file that cannot be truncated is removed. Neither
/// makes a name. No file, or a name that is not a regular file (never read as a record), is
/// nothing to empty. An error (other than the file going meanwhile) is returned: the caller
/// fails rather than place a store beside a record that could name it.
pub(crate) fn discard_record(rdy_dir: &Path) -> io::Result<()> {
    let path = rdy_dir.join(RECORD_DIR).join(RECORD_FILE);
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    match pio::open_no_follow(OpenOptions::new().write(true).truncate(true), &path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// Removes the record from the run directory `run`: an entry point that made the run directory
/// removes it as it ends (`handle::ProjectEntry`), so a direct init leaves no run state (an open
/// makes none).
pub(crate) fn remove_record_in(run: &Path) {
    let _ = std::fs::remove_file(run.join(RECORD_FILE));
}

/// Test hook: which path the first batch after open took.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FirstBatchPath {
    /// The open-move tables were reused.
    Reused,
    /// The full reconcile ran, for this reason.
    Full(&'static str),
}

/// Test hook: the first batch after open of a watched project.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct FirstBatchReport {
    pub path: FirstBatchPath,
    /// What the batch logged.
    pub logged: TransitionsV1,
    /// What the full reconcile gives for the same batch, when the watch asked for it (it builds
    /// the next state's whole sets, after the batch's own computation).
    pub full: Option<TransitionsV1>,
}

#[derive(Default)]
struct Watch {
    shadow: bool,
    partial_history: bool,
    report: Option<FirstBatchReport>,
}

static WATCHED: Mutex<BTreeMap<PathBuf, Watch>> = Mutex::new(BTreeMap::new());

fn watched<T>(f: impl FnOnce(&mut BTreeMap<PathBuf, Watch>) -> T) -> T {
    f(&mut WATCHED.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Test hook: records the next first batches after open of the project at `root`
/// ([`first_batch_for_tests`]); with `shadow`, each also runs the full reconcile to compare.
#[doc(hidden)]
pub fn watch_first_batch_for_tests(root: &Path, shadow: bool) {
    watched(|w| {
        let e = w.entry(root.to_path_buf()).or_default();
        e.shadow = shadow;
        e.report = None;
    });
}

/// Test hook: the first batches after open of the project at `root` see an incomplete history.
#[doc(hidden)]
pub fn partial_history_for_tests(root: &Path, on: bool) {
    watched(|w| w.entry(root.to_path_buf()).or_default().partial_history = on);
}

/// Test hook: the last first batch after open of the watched project at `root`, taken.
#[doc(hidden)]
pub fn first_batch_for_tests(root: &Path) -> Option<FirstBatchReport> {
    watched(|w| w.get_mut(root).and_then(|e| e.report.take()))
}

/// Test hook: the record of the project at `root`, as its file's bytes.
#[doc(hidden)]
pub fn record_bytes_for_tests(root: &Path) -> Option<Vec<u8>> {
    std::fs::read(record_path(root)).ok()
}

/// Test hook: replaces the record's file of the project at `root` with `bytes`, or removes it.
#[doc(hidden)]
pub fn set_record_bytes_for_tests(root: &Path, bytes: Option<&[u8]>) -> io::Result<()> {
    let path = record_path(root);
    match bytes {
        Some(b) => std::fs::write(path, b),
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

impl Rdy {
    /// Whether this handle runs rdy's own detectors (a test may set others).
    fn own_detectors(&self) -> bool {
        let own: &[&dyn crate::tensions::Detector] = &crate::tensions::DETECTORS;
        std::ptr::eq(self.detectors, own)
    }

    /// The loaded pack's digest, computed once per pack.
    fn pack_digest(&self) -> Hash {
        let mut held = self.baseline_pack.lock().unwrap_or_else(|e| e.into_inner());
        match &*held {
            Some((p, h)) if Arc::ptr_eq(p, &self.pack) => *h,
            _ => {
                let h = crate::readiness::assessment::pack_digest(&self.pack);
                *held = Some((Arc::clone(&self.pack), h));
                h
            }
        }
    }

    /// Whether the first batch after open from `prev` to `next` may reuse the store's
    /// open-move tables; else the reason it may not.
    fn baseline_holds(&self, prev: &ReadState, next: &ReadState) -> Result<(), &'static str> {
        if self.transition_error.is_some() {
            return Err("failure");
        }
        if !self.own_detectors()
            || !std::ptr::eq(prev.detectors, self.detectors)
            || !std::ptr::eq(next.detectors, self.detectors)
        {
            return Err("detectors");
        }
        if prev.error.is_some() || next.error.is_some() {
            return Err("state");
        }
        let Some(record) = read_record(&self.root) else {
            return Err("no_record");
        };
        let Ok(Some((end, frame))) = self.store.last_sealed_frame() else {
            return Err("no_marker");
        };
        if (record.end_segment, record.end_offset) != (end.segment, end.offset) {
            return Err("end");
        }
        if record.frame != frame.to_string() {
            return Err("frame");
        }
        if prev.seq != end {
            return Err("state");
        }
        if !Arc::ptr_eq(&prev.pack, &self.pack)
            || !Arc::ptr_eq(&next.pack, &self.pack)
            || !Arc::ptr_eq(&prev.areas, &next.areas)
            || record.pack != self.pack_digest().to_string()
        {
            return Err("pack");
        }
        if record.build != crate::BUILD {
            return Err("build");
        }
        let partial = watched(|w| w.get(&self.root).is_some_and(|e| e.partial_history));
        if partial
            || !matches!(prev.history_frontier(), Ok(None))
            || !matches!(next.history_frontier(), Ok(None))
        {
            return Err("history");
        }
        Ok(())
    }

    /// The moves of the first batch after open, from `prev` to `next`, for a batch of `frames`
    /// under `cause`: around the step `step` when the record holds and the step carries, else
    /// the full reconcile against the open-move tables. Both give the same moves.
    pub(crate) fn first_batch_moves(
        &self,
        prev: &ReadState,
        next: &ReadState,
        frames: &[(u8, Hash)],
        cause: Option<Cause>,
        step: Option<&CarryStep>,
    ) -> Result<TransitionsV1, RdyError> {
        let full = || transitions::reconcile_moves(next, Some(prev), frames, cause);
        let holds = match step {
            Some(s) => self.baseline_holds(prev, next).map(|()| s),
            None => Err("step"),
        };
        let reused = match holds {
            Ok(step) => {
                let landed = !self.has_foreign_feature();
                let fresh = |set: &TensionSet| match step {
                    CarryStep::Commit { ops, .. } => self.writes_fresh(prev, set, ops),
                    _ => true,
                };
                match transitions::baseline_moves(prev, next, frames, cause, step, landed, &fresh) {
                    Ok(Some(rec)) => Ok(rec),
                    _ => Err("carry"),
                }
            }
            Err(why) => Err(why),
        };
        let (rec, path) = match reused {
            Ok(rec) => (rec, FirstBatchPath::Reused),
            Err(why) => (full()?, FirstBatchPath::Full(why)),
        };
        let shadow = watched(|w| w.get(&self.root).map(|e| e.shadow));
        if let Some(shadow) = shadow {
            let full = if shadow { Some(full()?) } else { None };
            let report = FirstBatchReport {
                path,
                logged: rec.clone(),
                full,
            };
            watched(|w| {
                if let Some(e) = w.get_mut(&self.root) {
                    e.report = Some(report);
                }
            });
        }
        Ok(rec)
    }

    /// Replaces the record after a batch that logged its moves: the store's last sealed batch
    /// now folds to the logged state's sets. Only with rdy's own detectors; a failure to write
    /// leaves the old record, which no longer names the store's last batch.
    pub(crate) fn stamp_baseline(&self) {
        if !self.own_detectors() {
            return;
        }
        let Ok(Some((end, frame))) = self.store.last_sealed_frame() else {
            return;
        };
        let record = Record {
            format: FORMAT,
            end_segment: end.segment,
            end_offset: end.offset,
            frame: frame.to_string(),
            pack: self.pack_digest().to_string(),
            build: crate::BUILD.to_string(),
        };
        let _ = write_record(&self.root, &record);
    }
}

#[cfg(test)]
mod tests {
    //! D-77GYQ pins. They live beside the guard, in the crate's own unit tests: a new top-level
    //! file in `tests/` would be a new test binary.
    use super::*;
    use crate::tensions::set::{canon_part_runs, full_builds};
    use crate::tensions::{DETECTORS, drift};
    use crate::{Session, WriteRequest, WriteResult};
    use rdy_model::BlockId;
    use rdy_model::Role;
    use serde_json::{Value, json};

    fn writer(view: &str) -> Session {
        Session::human(format!("human:{view}"), Role::Writer).unwrap()
    }

    fn founder() -> Session {
        Session::human("human:founder".into(), Role::Approver).unwrap()
    }

    fn put(r: &mut Rdy, view: &str, ops: Value) -> WriteResult {
        r.write(
            &writer(view),
            WriteRequest {
                view: view.into(),
                ops: serde_json::from_value(ops).unwrap(),
                justification: None,
                message: format!("write to {view}"),
            },
        )
        .unwrap_or_else(|e| panic!("write to {view}: {e}"))
    }

    fn upd(r: &mut Rdy, view: &str, id: &BlockId, body: &str) {
        put(
            r,
            view,
            json!([{"op": "update", "id": id.to_string(), "body": body}]),
        );
    }

    fn land(r: &mut Rdy, view: &str) {
        let p = r
            .propose(&writer(view), view, view, Some("test summary"))
            .unwrap_or_else(|e| panic!("propose {view}: {e}"));
        r.land(&founder(), &p.id)
            .unwrap_or_else(|e| panic!("land {view}: {e}"));
    }

    fn bid(w: &WriteResult, name: &str) -> BlockId {
        BlockId::parse(&w.created[name]).unwrap()
    }

    /// The claims of the fixture's landed doc.
    struct Claims {
        section: BlockId,
        fees: BlockId,
        refunds: BlockId,
        support: BlockId,
    }

    /// A landed doc with four claims and two that cite one each (`fees`, `terms`), and
    /// `unrelated` more claims; then tensions and suspects away from what each case's first
    /// batch moves: an open edit collision (views `x` and `y` on `refunds`), one resolved before
    /// (views `z` and `w` on `support`, `w` excluded), and an open suspect (the claim that cites
    /// `terms`, after a landed update of `terms`). View `l` holds an update of `fees` for a case
    /// to land: its landing raises a suspect.
    fn fixture(unrelated: usize) -> (tempfile::TempDir, Claims) {
        let d = tempfile::tempdir().unwrap();
        let mut r = Rdy::init(d.path(), "rdy-standard").unwrap();
        // the run directory a daemon's start leaves, with its start lock and the record's empty
        // file: the record goes only there
        let run = d.path().join(".rdy").join(RECORD_DIR);
        pio::create_private_dir(&run).unwrap();
        std::fs::write(run.join(rdy_store::layout::START_LOCK_FILE), b"").unwrap();
        std::fs::write(run.join(RECORD_FILE), b"").unwrap();
        let w = put(
            &mut r,
            "base",
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
                {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
                {"op": "create", "type": "claim", "id": "$f", "parent": "$s", "body": "Fees are charged monthly."},
                {"op": "create", "type": "claim", "id": "$r", "parent": "$s", "body": "Refunds take a week."},
                {"op": "create", "type": "claim", "id": "$p", "parent": "$s", "body": "Support answers in a day."},
                {"op": "create", "type": "claim", "id": "$t", "parent": "$s", "body": "Terms renew yearly."}
            ]),
        );
        let (section, fees) = (bid(&w, "$s"), bid(&w, "$f"));
        let (refunds, support, terms) = (bid(&w, "$r"), bid(&w, "$p"), bid(&w, "$t"));
        put(
            &mut r,
            "base",
            json!([
                {"op": "create", "type": "claim", "parent": section.to_string(),
                 "body": format!("Billing builds on {{{{{fees}}}}}.")},
                {"op": "create", "type": "claim", "parent": section.to_string(),
                 "body": format!("Renewal builds on {{{{{terms}}}}}.")}
            ]),
        );
        let c = Claims {
            section,
            fees,
            refunds,
            support,
        };
        if unrelated > 0 {
            let ops: Vec<Value> = (0..unrelated)
                .map(|i| {
                    json!({"op": "create", "type": "claim", "parent": c.section.to_string(),
                       "body": format!("Unrelated rule number {i} holds for every account.")})
                })
                .collect();
            put(&mut r, "base", Value::Array(ops));
        }
        land(&mut r, "base");
        upd(&mut r, "m", &terms, "Terms renew each year.");
        land(&mut r, "m");
        upd(&mut r, "x", &c.refunds, "Refunds take a week, by x.");
        upd(&mut r, "y", &c.refunds, "Refunds take a week, by y.");
        upd(&mut r, "z", &c.support, "Support answers in a day, by z.");
        upd(&mut r, "w", &c.support, "Support answers in a day, by w.");
        let gone: Vec<String> = r
            .read()
            .included("w")
            .iter()
            .map(|h| h.to_string())
            .collect();
        r.view_exclude(&writer("w"), "w", &gone, true).unwrap();
        upd(&mut r, "l", &c.fees, "Fees are charged yearly.");
        let reader = r.store().reader();
        assert!(
            !reader.open_tensions().unwrap().is_empty(),
            "an open tension"
        );
        assert!(
            !reader.open_suspects().unwrap().is_empty(),
            "an open suspect"
        );
        drop(reader);
        r.close().unwrap();
        (d, c)
    }

    /// `rec` without its clock reading.
    fn moves(mut rec: TransitionsV1) -> TransitionsV1 {
        rec.at_ms = 0;
        rec
    }

    /// Each move's cause, and each re-key pair (the id, the id it replaces or is replaced by).
    type CausesAndRekeys = (Vec<Cause>, Vec<(Hash, Option<Hash>)>);

    fn causes_and_rekeys(rec: &TransitionsV1) -> CausesAndRekeys {
        let mut causes = vec![];
        let mut rekeys = vec![];
        for m in rec.resolved.iter().chain(&rec.opened) {
            causes.push(m.why.cause);
            rekeys.push((m.tension, m.rekey));
        }
        for m in rec.gone.iter().chain(&rec.new) {
            causes.push(m.why.cause);
        }
        (causes, rekeys)
    }

    /// Opens the project at `dir`, watched with the full reconcile beside it.
    fn reopen(dir: &Path) -> Rdy {
        let r = Rdy::open(dir).unwrap();
        watch_first_batch_for_tests(r.root(), true);
        r
    }

    /// The first batch's report: it logged what the full reconcile gives, causes and re-keys
    /// included, and nothing is left unlogged.
    fn checked(r: &Rdy, case: &str) -> FirstBatchReport {
        let rep = first_batch_for_tests(r.root()).unwrap_or_else(|| panic!("{case}: no batch"));
        let full = rep.full.clone().expect("the shadow reconcile");
        assert_eq!(
            causes_and_rekeys(&rep.logged),
            causes_and_rekeys(&full),
            "{case}: causes and re-keys"
        );
        assert_eq!(moves(rep.logged.clone()), moves(full), "{case}: moves");
        assert_eq!(r.fsck().unwrap().unlogged_moves, 0, "{case}: unlogged");
        rep
    }

    fn reused(r: &Rdy, case: &str) -> TransitionsV1 {
        let rep = checked(r, case);
        assert_eq!(rep.path, FirstBatchPath::Reused, "{case}");
        rep.logged
    }

    fn full(r: &Rdy, case: &str, why: &'static str) -> TransitionsV1 {
        let rep = checked(r, case);
        assert_eq!(rep.path, FirstBatchPath::Full(why), "{case}");
        rep.logged
    }

    fn json_record(dir: &Path, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) {
        let bytes = record_bytes_for_tests(dir).expect("a record");
        let mut v: serde_json::Map<String, Value> = serde_json::from_slice(&bytes).unwrap();
        edit(&mut v);
        set_record_bytes_for_tests(dir, Some(&serde_json::to_vec(&v).unwrap())).unwrap();
    }

    /// r68010: the first batch after open logs what the full reconcile gives, whether it reuses
    /// the open-move tables (a valid record, each kind of step) or reconciles in full (a pack,
    /// build or detector change, another process's write, a missing or damaged record, a
    /// transition that failed, a crash before the record was replaced, an incomplete history).
    /// Each case compares the causes (reopened against the batch's own) and the re-key pairs.
    #[test]
    fn r68010_first_batch_equals_full() {
        let (d, c) = fixture(0);
        let dir = d.path();
        assert!(
            record_bytes_for_tests(dir).is_some(),
            "the fixture's batches left a record"
        );

        // a valid record: a commit that opens a collision beside the unrelated ones
        let mut r = reopen(dir);
        upd(&mut r, "v", &c.support, "Support answers in a day, by v.");
        let rec = reused(&r, "commit");
        assert!(
            !rec.opened.is_empty(),
            "the commit opened a collision: {rec:?}"
        );
        r.close().unwrap();

        // a view op that resolves a collision
        let mut r = reopen(dir);
        let gone: Vec<String> = r
            .read()
            .included("y")
            .iter()
            .map(|h| h.to_string())
            .collect();
        r.view_exclude(&writer("y"), "y", &gone, true).unwrap();
        let rec = reused(&r, "view op");
        assert!(
            !rec.resolved.is_empty(),
            "the exclude resolved a collision: {rec:?}"
        );
        let p = r
            .propose(&writer("l"), "l", "l", Some("test summary"))
            .unwrap();
        r.close().unwrap();

        // a landing that raises a suspect (proposed before: the propose is a batch of its own)
        let mut r = reopen(dir);
        r.land(&founder(), &p.id).unwrap();
        let rec = reused(&r, "landing");
        assert!(!rec.new.is_empty(), "the landing raised a suspect: {rec:?}");
        r.close().unwrap();

        // a tag, which moves nothing
        let mut r = reopen(dir);
        let at = r.read().canon_head.map(|h| h.to_string());
        r.tag(&founder(), "v1.0.0", at.as_deref(), None).unwrap();
        if let Some(rep) = first_batch_for_tests(r.root()) {
            assert_eq!(rep.path, FirstBatchPath::Reused, "tag");
            assert_eq!(moves(rep.logged), moves(rep.full.unwrap()), "tag");
        }
        r.close().unwrap();

        // a pack change while no rdy ran: severity re-keys every collision
        std::fs::write(
            dir.join(".rdy/packs/soft.yaml"),
            "name: soft\nversion: \"1\"\nextends: rdy-standard\ntensions:\n  edit_collision: advisory\n",
        )
        .unwrap();
        std::fs::write(dir.join(".rdy.yaml"), "pack: soft\n").unwrap();
        let mut r = reopen(dir);
        upd(&mut r, "x", &c.refunds, "Refunds take a week, by x again.");
        let rec = full(&r, "pack", "pack");
        let (causes, rekeys) = causes_and_rekeys(&rec);
        assert!(causes.contains(&Cause::Reopened), "{rec:?}");
        assert!(rekeys.iter().any(|(_, k)| k.is_some()), "{rec:?}");
        r.close().unwrap();

        // a build change
        json_record(dir, |v| {
            v.insert("build".into(), json!("another build"));
        });
        let mut r = reopen(dir);
        upd(
            &mut r,
            "x",
            &c.refunds,
            "Refunds take a week, by x once more.",
        );
        full(&r, "build", "build");
        r.close().unwrap();

        // other detectors (all but edit collision): the batch reconciles in full, resolving the
        // collisions, and keeps no record
        let fewer: &'static [&'static dyn crate::tensions::Detector] = &DETECTORS[1..];
        let mut r = reopen(dir);
        r.set_detectors_for_tests(fewer);
        upd(
            &mut r,
            "x",
            &c.refunds,
            "Refunds take a week, by x, detectors.",
        );
        let rec = full(&r, "detectors", "detectors");
        assert!(!rec.resolved.is_empty(), "{rec:?}");
        r.close().unwrap();
        let mut r = reopen(dir);
        upd(
            &mut r,
            "x",
            &c.refunds,
            "Refunds take a week, by x, after detectors.",
        );
        full(&r, "after other detectors", "end");
        r.close().unwrap();

        // another process's write, by a build with other detectors that keeps no record
        let mut other = Rdy::open(dir).unwrap();
        other.set_detectors_for_tests(fewer);
        upd(
            &mut other,
            "y",
            &c.refunds,
            "Refunds take a week, by y elsewhere.",
        );
        other.close().unwrap();
        let mut r = reopen(dir);
        upd(&mut r, "x", &c.refunds, "Refunds take a week, by x after.");
        full(&r, "another process", "end");
        r.close().unwrap();

        // a missing record, a damaged one, one with an unknown key
        set_record_bytes_for_tests(dir, None).unwrap();
        let mut r = reopen(dir);
        upd(
            &mut r,
            "z",
            &c.support,
            "Support answers in a day, by z again.",
        );
        full(&r, "missing", "no_record");
        r.close().unwrap();
        set_record_bytes_for_tests(dir, Some(b"{\"format\": 1, \"end_seg")).unwrap();
        let mut r = reopen(dir);
        upd(
            &mut r,
            "z",
            &c.support,
            "Support answers in a day, by z, damaged.",
        );
        full(&r, "damaged", "no_record");
        r.close().unwrap();
        json_record(dir, |v| {
            v.insert("extra".into(), json!(1));
        });
        let mut r = reopen(dir);
        upd(
            &mut r,
            "z",
            &c.support,
            "Support answers in a day, by z, unknown.",
        );
        full(&r, "unknown key", "no_record");
        r.close().unwrap();

        // a transition that failed since open
        let mut r = reopen(dir);
        r.transition_error = Some(RdyError::new(crate::E_INTERNAL, "test", "test"));
        upd(
            &mut r,
            "z",
            &c.support,
            "Support answers in a day, by z, failed.",
        );
        full(&r, "failure", "failure");
        r.close().unwrap();

        // a crash after the seal, before the record was replaced
        let kept = record_bytes_for_tests(dir).unwrap();
        let mut r = Rdy::open(dir).unwrap();
        upd(
            &mut r,
            "z",
            &c.support,
            "Support answers in a day, by z, crash.",
        );
        r.close().unwrap();
        set_record_bytes_for_tests(dir, Some(&kept)).unwrap();
        let mut r = reopen(dir);
        upd(&mut r, "x", &c.refunds, "Refunds take a week, by x, crash.");
        full(&r, "crash", "end");
        r.close().unwrap();

        // an incomplete history
        let mut r = reopen(dir);
        partial_history_for_tests(r.root(), true);
        upd(
            &mut r,
            "x",
            &c.refunds,
            "Refunds take a week, by x, partial.",
        );
        full(&r, "history", "history");
        partial_history_for_tests(r.root(), false);
        r.close().unwrap();

        // and the record holds again after each of them
        let mut r = reopen(dir);
        upd(
            &mut r,
            "v",
            &c.support,
            "Support answers in a day, by v, at last.",
        );
        reused(&r, "valid again");
        r.close().unwrap();

        // with no run directory, no record is kept and none is made: the batch reconciles in
        // full
        std::fs::remove_dir_all(dir.join(".rdy").join(RECORD_DIR)).unwrap();
        let mut r = reopen(dir);
        upd(
            &mut r,
            "z",
            &c.support,
            "Support answers in a day, by z, no run.",
        );
        full(&r, "no run directory", "no_record");
        r.close().unwrap();
        assert!(!dir.join(".rdy").join(RECORD_DIR).exists(), "no run state");
    }

    /// The work counters of this thread.
    fn work() -> [u64; 5] {
        [
            full_builds(),
            canon_part_runs(),
            drift::candidate_pairs_checked(),
            drift::history_steps_read(),
            drift::canon_blocks_examined(),
        ]
    }

    /// r68010: with a valid record and a complete history, the first batch after open does no
    /// full build and no canon-part run, and its drift work does not follow the unrelated
    /// store's size. Counted, never timed.
    #[test]
    fn r68010_valid_baseline_bounds_incremental_work() {
        let mut seen = vec![];
        for unrelated in [4, 120] {
            let (d, c) = fixture(unrelated);
            let mut r = Rdy::open(d.path()).unwrap();
            watch_first_batch_for_tests(r.root(), false);
            let before = work();
            upd(&mut r, "v", &c.support, "Support answers in a day, by v.");
            let after = work();
            let rep = first_batch_for_tests(r.root()).expect("a first batch");
            assert_eq!(rep.path, FirstBatchPath::Reused, "{unrelated}");
            let spent: Vec<u64> = after.iter().zip(before).map(|(a, b)| a - b).collect();
            assert_eq!(spent[0], 0, "no full build: {spent:?}");
            assert_eq!(spent[1], 0, "no canon-part run: {spent:?}");
            seen.push(spent);
            r.close().unwrap();
        }
        assert_eq!(
            seen[0], seen[1],
            "the work does not follow the store's size"
        );
    }

    /// D-122E5 with df3: a record write into a run directory with no record file (a delete
    /// removed it, or no daemon's start made it) makes nothing there: no record, no temporary
    /// file, no other name. The first batch after that reconciles in full and writes nothing.
    #[test]
    fn df3_a_record_write_without_its_file_makes_no_name() {
        let (d, c) = fixture(0);
        let dir = d.path();
        let run = dir.join(".rdy").join(RECORD_DIR);
        set_record_bytes_for_tests(dir, None).unwrap();
        let names = || -> Vec<String> {
            let mut n: Vec<String> = std::fs::read_dir(&run)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            n.sort();
            n
        };
        let before = names();
        let mut r = reopen(dir);
        upd(&mut r, "v", &c.support, "Support answers in a day, by v.");
        full(&r, "no record file", "no_record");
        upd(
            &mut r,
            "v",
            &c.support,
            "Support answers in a day, by v again.",
        );
        r.close().unwrap();
        assert_eq!(names(), before, "a record write made a name");
        assert!(record_bytes_for_tests(dir).is_none(), "a record was made");
    }

    /// D-77GYQ: a write replaces the record's bytes in place, so a reader may meet an empty file
    /// or a part of a record. Neither reads as a record: the first batch reconciles in full. A
    /// record file left from an earlier start keeps its bytes when a start makes the file.
    #[test]
    fn r68010_an_empty_or_torn_record_is_no_record() {
        let (d, _) = fixture(0);
        let dir = d.path();
        let whole = record_bytes_for_tests(dir).expect("the fixture's batches left a record");
        assert!(read_record(dir).is_some(), "the whole record reads");
        for len in 0..whole.len() {
            set_record_bytes_for_tests(dir, Some(&whole[..len])).unwrap();
            assert!(
                read_record(dir).is_none(),
                "a prefix of {len} bytes read as a record"
            );
        }
        set_record_bytes_for_tests(dir, Some(&whole)).unwrap();
        let start = rdy_store::start_lock::StartGuard::try_take(&dir.join(".rdy"))
            .unwrap()
            .expect("the start lock");
        start.make_record_file().unwrap();
        drop(start);
        assert_eq!(
            record_bytes_for_tests(dir),
            Some(whole),
            "the start kept the record"
        );
    }

    /// A test hang guard: far past the work it waits for.
    const HANG: std::time::Duration = std::time::Duration::from_secs(120);

    /// The names in the project's `.rdy/run`, sorted; None when the directory does not stand.
    fn run_names(dir: &Path) -> Option<Vec<String>> {
        let entries = std::fs::read_dir(dir.join(".rdy").join(RECORD_DIR)).ok()?;
        let mut n: Vec<String> = entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        n.sort();
        Some(n)
    }

    /// A doc of its own in view `v`: a batch that logs its moves.
    fn new_doc(r: &mut Rdy, title: &str) -> WriteResult {
        put(
            r,
            "v",
            json!([{"op": "create", "type": "doc", "id": "$d",
                    "fields": {"title": title, "doc_type": "page"}}]),
        )
    }

    /// A project at `dir` as init leaves it, with one batch: no run state.
    fn fresh(dir: &Path) {
        let mut r = Rdy::init(dir, "rdy-standard").unwrap();
        new_doc(&mut r, "First");
        r.close().unwrap();
    }

    /// [`fresh`], then the run state a daemon's start leaves (its start lock and the record's
    /// empty file, made as the start makes it), then a direct batch that replaced the record.
    fn daemon_made(dir: &Path) {
        fresh(dir);
        let start = rdy_store::start_lock::StartGuard::try_take(&dir.join(".rdy"))
            .unwrap()
            .expect("the start lock");
        start.make_record_file().unwrap();
        drop(start);
        let mut r = Rdy::open(dir).unwrap();
        new_doc(&mut r, "Stamped");
        r.close().unwrap();
        assert!(read_record(dir).is_some(), "the batch replaced the record");
    }

    /// Whether the record of the closed project at `dir` names its store's last sealed batch.
    fn names_the_store(dir: &Path) -> bool {
        let r = Rdy::open(dir).unwrap();
        let (end, frame) = r.store().last_sealed_frame().unwrap().expect("a batch");
        r.close().unwrap();
        read_record(dir).is_some_and(|rec| {
            (rec.end_segment, rec.end_offset, rec.frame)
                == (end.segment, end.offset, frame.to_string())
        })
    }

    /// r6904: with no daemon and no record file a daemon made, each direct process's first
    /// batch reconciles in full, logs exactly what the full reconcile gives, and leaves no
    /// baseline name: with no run directory (as init leaves a project) and with one that a
    /// start left without the record's file.
    #[test]
    fn r6904_no_daemon_fallback_equals_full() {
        for run_stands in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let dir = d.path();
            fresh(dir);
            if run_stands {
                let start = rdy_store::start_lock::StartGuard::try_take(&dir.join(".rdy"))
                    .unwrap()
                    .expect("the start lock");
                drop(start);
            }
            let before = run_names(dir);
            assert_eq!(before.is_some(), run_stands, "{before:?}");
            for process in ["first", "second"] {
                let case = format!("{process} process, run directory {run_stands}");
                let mut r = reopen(dir);
                new_doc(&mut r, &case);
                full(&r, &case, "no_record");
                r.close().unwrap();
                assert_eq!(run_names(dir), before, "{case}: a baseline name");
                assert!(record_bytes_for_tests(dir).is_none(), "{case}: a record");
            }
        }
    }

    /// r6904: a record write with no record file makes no name in `.rdy/run`: the names listed
    /// while the write is held (a test barrier) are the names after it, and the process leaves
    /// what stood before. With no run directory and with one a start left.
    #[test]
    fn r6904_missing_record_write_makes_no_names() {
        for run_stands in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let dir = d.path();
            fresh(dir);
            if run_stands {
                let start = rdy_store::start_lock::StartGuard::try_take(&dir.join(".rdy"))
                    .unwrap()
                    .expect("the start lock");
                drop(start);
            }
            let before = run_names(dir);
            let (reached, release) = hold_record_write(dir);
            let mut r = Rdy::open(dir).unwrap();
            std::thread::scope(|s| {
                let w = s.spawn(|| new_doc(&mut r, "Held"));
                reached
                    .recv_timeout(HANG)
                    .expect("the batch writes its record");
                let held = run_names(dir);
                release.send(()).unwrap();
                w.join().unwrap();
                assert_eq!(run_names(dir), held, "{run_stands}: the write made a name");
            });
            assert!(record_bytes_for_tests(dir).is_none(), "{run_stands}");
            r.close().unwrap();
            assert_eq!(run_names(dir), before, "{run_stands}: run state left");
        }
    }

    /// r6904: a record whose file, run directory or project goes while its write is held,
    /// before the write checks the project or after the check and before it opens the file, is
    /// never made again: no record, no temporary name, no run directory, no project.
    #[test]
    fn r6904_deleted_record_is_not_recreated() {
        #[derive(Clone, Copy, Debug)]
        enum Gone {
            File,
            Run,
            Project,
        }
        for point in [RecordWritePoint::BeforeCheck, RecordWritePoint::BeforeOpen] {
            for gone in [Gone::File, Gone::Run, Gone::Project] {
                let case = format!("{point:?}, {gone:?}");
                let base = tempfile::tempdir().unwrap();
                let dir = base.path().join("p");
                daemon_made(&dir);
                let before = run_names(&dir).expect("the run directory");
                let (reached, release) = hold_record_write_at(&dir, point);
                let mut r = Rdy::open(&dir).unwrap();
                std::thread::scope(|s| {
                    let w = s.spawn(|| new_doc(&mut r, "Held"));
                    reached
                        .recv_timeout(HANG)
                        .unwrap_or_else(|e| panic!("{case}: the write was not held: {e}"));
                    match gone {
                        Gone::File => set_record_bytes_for_tests(&dir, None).unwrap(),
                        Gone::Run => {
                            std::fs::remove_dir_all(dir.join(".rdy").join(RECORD_DIR)).unwrap()
                        }
                        Gone::Project => std::fs::remove_dir_all(&dir).unwrap(),
                    }
                    release.send(()).unwrap();
                    w.join().unwrap();
                });
                let check = |when: &str| match gone {
                    Gone::File => {
                        let mut left = before.clone();
                        left.retain(|n| n != RECORD_FILE);
                        assert_eq!(run_names(&dir), Some(left), "{case}, {when}");
                    }
                    Gone::Run => assert_eq!(run_names(&dir), None, "{case}, {when}"),
                    Gone::Project => assert!(
                        std::fs::symlink_metadata(&dir).is_err(),
                        "{case}, {when}: the project came back"
                    ),
                };
                check("after the write");
                // a removed project's store cannot checkpoint; nothing else is asked of it
                let _ = r.close();
                check("after the process");
            }
        }
    }

    /// r6904: a record write that fails neither fails nor undoes the batch it follows: the
    /// write is acknowledged, a new process reads it, the old record stays (it no longer names
    /// the store's last batch, so the next first batch reconciles in full and equals it), and
    /// that batch's record holds again.
    #[test]
    fn r6904_cache_failure_preserves_the_sealed_batch() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("p");
        daemon_made(&dir);
        let kept = record_bytes_for_tests(&dir).expect("the record");
        let names = run_names(&dir);
        fail_next_record_write_for_tests(&dir);
        let mut r = Rdy::open(&dir).unwrap();
        let before = r.store().log_end();
        new_doc(&mut r, "Acknowledged");
        let end = r.store().log_end();
        assert!(end > before, "the batch was sealed");
        let included = r.read().included("v");
        r.close().unwrap();
        assert_eq!(
            record_bytes_for_tests(&dir),
            Some(kept),
            "the record was replaced"
        );
        assert_eq!(run_names(&dir), names, "a name was made");

        let mut r = reopen(&dir);
        assert_eq!(r.store().log_end(), end, "the batch is in the log");
        assert_eq!(r.read().included("v"), included, "the batch reads back");
        new_doc(&mut r, "After the failure");
        full(&r, "stale record", "end");
        r.close().unwrap();
        assert!(names_the_store(&dir), "the record holds again");
        assert_eq!(run_names(&dir), names, "a name was made");
    }

    /// r6904: init into a directory whose `.rdy/run` stands from an earlier project (its start
    /// lock and a record that named that project's store) empties the record before the new
    /// store stands and makes no name: init's own first batch reconciles in full for want of a
    /// record (not for the old record's other end), and what record it keeps names the new
    /// store. The next process's first batch logs what the full reconcile gives.
    #[test]
    fn r6904_init_with_leftover_run_state_starts_full() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("p");
        daemon_made(&dir);
        let old = record_bytes_for_tests(&dir).expect("the old record");
        std::fs::remove_dir_all(dir.join(".rdy").join(rdy_store::layout::STORE_DIR)).unwrap();
        std::fs::remove_file(dir.join(".rdy.yaml")).unwrap();
        let before = run_names(&dir).expect("the leftover run directory");
        watch_first_batch_for_tests(&dir, true);
        let r = Rdy::init(&dir, "rdy-standard").unwrap();
        full(&r, "init", "no_record");
        r.close().unwrap();
        let left = record_bytes_for_tests(&dir);
        assert_ne!(left.as_ref(), Some(&old), "the old record stands");
        assert!(
            left.as_deref().is_none_or(<[u8]>::is_empty) || names_the_store(&dir),
            "the record names another store: {:?}",
            left.as_deref().map(String::from_utf8_lossy)
        );
        let mut after = run_names(&dir).expect("the run directory");
        after.retain(|n| n != RECORD_FILE);
        let mut want = before.clone();
        want.retain(|n| n != RECORD_FILE);
        assert_eq!(after, want, "init made a name");

        let mut r = reopen(&dir);
        new_doc(&mut r, "New project");
        checked(&r, "after init");
        r.close().unwrap();
    }
}
