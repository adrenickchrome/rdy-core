use crate::error::StoreError;
use crate::fileid::FileId;
use crate::format::{self, StoreFeatures};
use crate::fsutil;
use crate::holder::{Creation, FirstBatch, RefRules, RefWrite, StoreMode, Walk};
use crate::index::{Checked, Index, IndexEntry};
use crate::kinds::{self, BlobManifest, RefUpdate};
use crate::merge::Conflict;
use crate::overlay_reader::MoveOverlay;
use crate::plan::{BatchRedo, Held, NoneHeld, Resolver};
use crate::redaction_io::{RedactionCounts, VerifyReport};
use crate::segment::{
    CrashPoint, HEADER, Location, SegmentLog, SegmentReader, find_gap, find_unsealed, seg_path,
};
use crate::transition::{Transitions, TransitionsV1};
use crate::view::ViewOp;
use rdy_model::{
    Block, BlockId, Change, Hash, LandingRecord, Op, Proposal, RepoId, StateSnapshot, Tracking,
};
use serde::{Serialize, de::DeserializeOwned};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// The file a store creates when it opens and removes on a clean close. Finding it at open means the
/// last process died with the store open.
pub const INDEX_OPEN_SENTINEL: &str = "index.open";

/// Where `reindex` builds the new index before it renames it over `index.redb`.
const INDEX_TMP: &str = "index.redb.tmp";

pub(crate) const SEGMENT_MAX: u64 = 64 * 1024 * 1024;
const CHUNK: usize = 1024 * 1024;

/// The largest asset `rdy_asset` accepts. The store does not enforce it: only `put_blob` writes a
/// manifest-kind object, so no manifest whose bytes an agent chose is ever read as a blob.
pub const MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// What a blob's metadata permits ([`StoreReader::blob_state`]), read without its chunks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobState {
    /// The manifest is canonical and no removal masks it or a chunk. A byte read can still fail
    /// on a damaged or absent chunk.
    Readable,
    /// A removal masks the manifest or a chunk: the request of the earliest authorizing apply.
    Removed(Hash),
    /// No manifest-kind object has this hash.
    Missing,
}

/// What one `Store::open` did, for tests, `rdy` diagnostics and the QA gate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenReport {
    /// Torn or unacknowledged tails this open moved aside (the acknowledged boundary is the last
    /// valid batch marker).
    pub quarantined: Vec<PathBuf>,
    /// The `index.open` sentinel was present: the last process did not close the store.
    pub unclean_shutdown: bool,
    /// redb repaired the index at open or in its integrity check.
    pub redb_repaired: bool,
    /// The index was set aside and rebuilt from the whole log.
    pub index_rebuilt: bool,
    /// Frames replayed into the index by this open.
    pub caught_up_frames: u64,
    /// Index commits the catch-up made.
    pub catch_up_commits: u32,
}

/// The read half of a store (rdr1): the index, the segments read by position, the set cache and
/// the frame counter, all shared. A clone is cheap, `Send` and `Sync`, and reads only what the
/// index holds, which the writer applies after the log's sync, so it never sees a torn frame.
/// A reader cloned before a `reindex` keeps the index it was cloned with.
///
/// With held batches (plan M2e2, D-Z0EMP), a write indexes its frames before the batch's marker
/// and sync, so a clone on another thread can see an open batch that a failed seal or a kill
/// then removes. Index reads off the writer thread must not drive decisions on data an open
/// batch wrote: no refusal, no logged record, no notification. The writer decides; other threads
/// read the state it published after the seal.
#[derive(Clone)]
pub struct StoreReader {
    index: Arc<Index>,
    /// The segments this reader reads by position, under its move overlay if it has one
    /// ([`StoreReader::with_overlay`]).
    log: LogView,
    shared: Arc<ReaderShared>,
    /// trk1: the project pack's tracking fields, which the freeze checks let change on a frozen
    /// decision. Empty until the engine calls [`Store::set_tracking`].
    tracking: Arc<Tracking>,
    /// The redaction epoch of the reader family when this reader was taken (a clone keeps it).
    epoch: u64,
    /// The masks of recorded requests this reader reads as applied (`redaction_preview_reader`);
    /// None for every other reader.
    preview: Option<Arc<crate::redaction::Preview>>,
    /// Whether this reader checks the full history (`full_history_reader`): it has no
    /// incomplete history's frontier, so no partial-history exception applies, while the
    /// history ref itself is kept as it is. False for every other reader.
    pub(crate) full_history: bool,
}

/// The log a reader reads by position ([`StoreReader::segments`]): the store's segments, and the
/// frames of the move overlay the reader reads under, past the live end, if it has one. The
/// reads it names here (`read_hashed`, `header`, `for_each_from`, `for_each_view_from`) read
/// the overlay's frames past the live end and the live log before it. It dereferences to the
/// segments for every other read, which reads the live log alone.
#[derive(Clone)]
pub(crate) struct LogView {
    shared: Arc<ReaderShared>,
    overlay: Option<Arc<MoveOverlay>>,
}

impl std::ops::Deref for LogView {
    type Target = SegmentReader;

    fn deref(&self) -> &SegmentReader {
        &self.shared.segments
    }
}

impl LogView {
    /// The live log of `shared`, with no overlay.
    fn live(shared: &Arc<ReaderShared>) -> LogView {
        LogView {
            shared: Arc::clone(shared),
            overlay: None,
        }
    }

    /// The overlay whose frames start at `loc`'s side of the live end, if `loc` is past it.
    fn past_end(&self, loc: Location) -> Option<&MoveOverlay> {
        self.overlay.as_deref().filter(|o| o.holds(loc))
    }

    /// `SegmentReader::read_hashed`, under the overlay.
    pub(crate) fn read_hashed(&self, loc: Location) -> std::io::Result<(u8, Hash, Vec<u8>)> {
        match self.past_end(loc) {
            Some(o) => o.read_hashed(loc),
            None => self.shared.segments.read_hashed(loc),
        }
    }

    /// `SegmentReader::header`, under the overlay.
    pub(crate) fn header(&self, loc: Location) -> std::io::Result<Option<(u32, u8, Hash)>> {
        match self.past_end(loc) {
            Some(o) => Ok(o.header(loc)),
            None => self.shared.segments.header(loc),
        }
    }

    /// `SegmentReader::for_each_view_from`, under the overlay.
    pub(crate) fn for_each_view_from<E: From<std::io::Error>>(
        &self,
        from: Location,
        upto: Location,
        holes: &crate::segment::Holes,
        f: impl FnMut(Location, crate::segment::FrameView<'_>, Location) -> Result<(), E>,
    ) -> Result<(), E> {
        match &self.overlay {
            Some(o) => {
                crate::overlay_reader::walk_view(&self.shared.segments, o, from, upto, holes, f)
            }
            None => self
                .shared
                .segments
                .for_each_view_from(from, upto, holes, f),
        }
    }

    /// `SegmentReader::for_each_from`, under the overlay.
    pub(crate) fn for_each_from<E: From<std::io::Error>>(
        &self,
        from: Location,
        upto: Location,
        mut f: impl FnMut(Location, u8, Hash, &[u8], Location) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.overlay.is_none() {
            return self.shared.segments.for_each_from(from, upto, f);
        }
        self.for_each_view_from(
            from,
            upto,
            &crate::segment::NO_HOLES,
            |loc, v, next| match v.payload {
                Some(p) => f(loc, v.kind, v.hash, p, next),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "a walk with no holes met a frame with no payload",
                )
                .into()),
            },
        )
    }
}

/// One open of a store, held by a plan checked or prepared on it. It holds a weak share of the
/// open's `ReaderShared`, so it is equal only to the generation of that same open: while it
/// exists the allocation is not reused for another, and a closed store's generation equals no
/// later open's. A reader under a move overlay ([`StoreReader::with_overlay`]) also holds a
/// weak share of that overlay: it reads the store as it will be after a move, at the overlay's
/// end, which no write of the live holder makes true, so it is the generation of no holder and
/// of no other overlay. It keeps no store, lock, reader or overlay alive.
#[derive(Clone, Debug)]
pub(crate) struct OpenGeneration {
    open: std::sync::Weak<ReaderShared>,
    overlay: Option<std::sync::Weak<MoveOverlay>>,
}

impl PartialEq for OpenGeneration {
    fn eq(&self, other: &OpenGeneration) -> bool {
        std::sync::Weak::ptr_eq(&self.open, &other.open)
            && match (&self.overlay, &other.overlay) {
                (None, None) => true,
                (Some(a), Some(b)) => std::sync::Weak::ptr_eq(a, b),
                _ => false,
            }
    }
}

/// What every reader of one store shares, whatever index it holds.
struct ReaderShared {
    dir: PathBuf,
    segments: SegmentReader,
    /// Per view, the head last read by `included` and the set it gave (chain1), for at most
    /// [`StoreReader::INCLUDED_SETS_MAX`] view names ([`IncludedSets`]). A write never updates
    /// it: the next read walks back to the cached head or to a checkpoint. `reindex` clears it.
    sets: Mutex<IncludedSets>,
    /// Object frames read by `get_raw` and `get_kind` (a test hook; reads take `&self`).
    frames_read: AtomicU64,
    /// Ref entries read by `refs_with_prefix` and `open_proposal_refs` (a test hook).
    refs_read: AtomicU64,
    /// Walks of the typed table by `for_each_object_of` (a test hook).
    kind_walks: AtomicU64,
    /// Log frames read by `visit_carried` (a test hook).
    carried_frames_read: AtomicU64,
    /// Full maps built by `snapshot_at`, by `full` hash (`crate::snapshot`): ids and version
    /// hashes only, never a block body. Each entry is tagged with the index and removal epoch it
    /// was read under; `set_index` (reindex) and `advance_epoch` clear it, and a reopen starts
    /// with an empty one.
    maps: crate::snapshot::MapCache,
    /// A test hook: while set, a landing that has a snapshot delta reads its map by the fold,
    /// as if its SNAPSHOT were not held (`StoreReader::fold_held_snapshots_for_tests`).
    fold_held: AtomicBool,
    /// The redaction epoch of this store family: zero at open; it advances once per newly synced
    /// apply batch, before any payload is erased. A reader whose captured epoch is older reads a
    /// state that predates content removal.
    epoch: Arc<AtomicU64>,
    /// The store's poisoned state, as its readers see it (`Store::poisoned`).
    poisoned: AtomicBool,
    /// Set when a removal failed after its apply was synced (E_REDACTION_PENDING): no reader of
    /// this family serves content again; a reopen finishes the removal.
    pending: AtomicBool,
    /// What the open permits: a read-only store refuses every write (E_STORE_READ_ONLY).
    access: Access,
    /// A read-only store's lock and private index directory, held until the last reader drops.
    /// Declared last: the readers' index is closed before the directory goes.
    _hold: Option<ReadOnlyHold>,
}

/// What a store's open permits ([`Store::access`]). A read-only store keeps its first unknown
/// read-only feature by name and the build that feature names.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Access {
    ReadWrite,
    ReadOnly {
        feature: String,
        required_rdy: String,
    },
    /// A follower of `repo_id` (D-AA4FD): it reads as a read-only store, and every ordinary
    /// write refuses before its fast path (E_STORE_FOLLOWER). Only the store's private recovery
    /// and the follow path (`crate::follower`) write.
    Follower {
        repo_id: RepoId,
    },
    /// The source of a port (D-G4PZX), opened by [`Store::open_source_read_only`]: it reads as a
    /// read-only store, and every write refuses (E_STORE_READ_ONLY, `StoreError::PortSource`).
    PortSource,
}

/// What every reader of a read-only store holds: the store's lock, so no process writes or
/// removes content beneath a read, and the private directory of the index built from the log,
/// removed when the last reader drops.
struct ReadOnlyHold {
    _lock: StoreLock,
    dir: tempfile::TempDir,
}

/// How an open treats a store that needs an upgrade (D-WWAK7). Neither policy stops a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenPolicy {
    /// Plan the upgrade, take the store lock, plan again and apply it, then open the upgraded
    /// store. A sealed upgrade whose completion is still to come opens with that completion
    /// pending: the engine runs its full fsck, then publishes `FORMAT`.
    AutoUpgrade,
    /// Refuse a store with planned steps or a pending completion (E_STORE_FORMAT, `the store
    /// needs an upgrade before it can open`), before any backup, append or mirror publication.
    RequireCurrent,
}

pub struct Store {
    dir: PathBuf,
    report: OpenReport,
    log: SegmentLog,
    /// The store's own reader, which holds the only store-side `Arc` of the index. None only once
    /// the clean close (`close` or `Drop`) has dropped it.
    reader: Option<StoreReader>,
    /// Declared after `reader`, so the database is closed before the lock is released (by this
    /// store; a caller that gave the lock to `open_locked` may hold it longer).
    _lock: StoreLock,
    faults: Faults,
    /// Set when a failed write could not be rolled back; every later write fails until reopen.
    ///
    /// A known double fault (final review, Minor 10): if a write fails after its batch was
    /// flushed with its marker (its index update failed) and the rollback's truncate then fails
    /// too, the batch stays in the log, marked, and the next open accepts it as acknowledged
    /// although this write returned an error. Under M1 the durable index was the boundary, so the
    /// same double fault left the batch out. Nothing acknowledged is lost either way; the caller
    /// of the failed write should read before retrying.
    poisoned: bool,
    /// Directories open fsynced because it created something in them (dur1).
    synced: Vec<PathBuf>,
    /// Set only at the end of a successful open, after the sentinel exists, and cleared by the
    /// clean close: gates `close` and `Drop`, so a store whose open failed neither removes a
    /// kill's sentinel nor does anything else on drop, and a store closes once.
    opened: bool,
    /// Frames written since the last checkpoint.
    pending: u64,
    /// When the last write finished, for `checkpoint_if_idle`.
    last_write: Instant,
    /// A write checkpoints once `pending` reaches this.
    checkpoint_frames: u64,
    /// Checkpoints this store has made.
    checkpoints: u64,
    /// The last checkpoint a write or `checkpoint_if_idle` attempted and could not make; cleared
    /// by the next success.
    checkpoint_error: Option<String>,
    /// Successful `write` calls since open (a test hook, atom1).
    writes: u64,
    /// The kind and hash of every data frame the last successful `write` appended, in order.
    last_batch: Vec<(u8, Hash)>,
    /// The end of the log right after the last successful `write`.
    last_batch_end: Location,
    /// Held batches are on (plan M2e2, D-Z0EMP): a `write` appends and indexes its frames but
    /// writes no marker and makes no sync, and `seal` ends the batch. Off after open.
    held: bool,
    /// While set, a sealed write runs no threshold span-mapping pass: a project seed and the
    /// receiving operations that write through the ordinary path map nothing (D-1ER84). Their
    /// end leaves what they wrote to the next compact (`Store::leave_received`).
    no_map_pass: bool,
    /// The segment size limit the log was given (`SEGMENT_MAX`, or a test's
    /// `set_segment_max`): a prepared batch's places follow it (`place_batch`).
    segment_max: u64,
    /// The held batch not yet sealed, if any.
    open: Option<OpenBatch>,
    /// Set by a failed seal: the index holds entries of frames the log no longer holds, so no
    /// checkpoint may make it durable, and the close removes it. The next open rebuilds it from
    /// the log, and a reindex rebuilds it at once.
    stale_index: bool,
    /// What the log's first sealed batch set (store format 15): the store's mode, which the ref
    /// rules of every write and replay follow, and where that batch ends.
    creation: Creation,
    /// The features the log's latest `meta/store_features` ref holds (sealed batches only).
    features: StoreFeatures,
    /// The features of the open held batch, when one of its writes activated a feature: they
    /// become `features` when the batch seals.
    held_features: Option<StoreFeatures>,
    /// Opened by the upgrade transaction ([`Store::open_unupgraded_locked`]): a `FORMAT` that
    /// still mirrors the manifest before the log's last upgrade receipt is accepted as it is.
    accept_pending: bool,
    /// A sealed upgrade whose `FORMAT` mirror is still the old one: the engine's full fsck and
    /// `crate::upgrade::publish_checked` are still to come, and every write is refused
    /// (`UpgradeRequired`) until [`Store::refresh_upgrade_pending`] finds the mirror published.
    completion_pending: bool,
    /// The last unheld batch's marker is synced and its index update has not finished: set by
    /// `append_and_index` between the two. The upgrade's commit (`commit_upgrade_refs`) reads it
    /// to keep a batch whose index update failed after its sync.
    synced_unindexed: bool,
    /// Whether the last [`Store::roll_back`] cut the log back: `None` until one runs. Read by
    /// [`Store::seal_reporting`], which clears it first.
    last_rollback: Option<bool>,
    /// The identity of the project's `.rdy` and `.rdy/store` at open, for a store in the project
    /// layout (D-BHHAH writer guard): every append checks that both still stand as they were.
    bound: Option<Bound>,
    /// Set once the bound check failed: this writer stops, and every later write is refused.
    lost: AtomicBool,
    /// The project's root lock, held for the life of this writable handle when it was taken
    /// ([`Store::hold_root_lock`]). Declared last: it goes after the store's own lock.
    _root: Option<crate::root_lock::RootLock>,
}

/// What became of a held batch the store could not seal or was asked to abandon (plan M4bc): an
/// import tells a confirmed rollback from one it cannot prove.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rollback {
    /// No batch was open, so nothing was cut.
    NothingOpen,
    /// The log was cut back to the batch's start: no frame of the batch stays. The handle is
    /// poisoned until reopen (its index holds entries of the cut frames).
    Confirmed,
    /// The cut failed or never ran: frames of the batch may stay in the log, and a complete
    /// marked batch (its seal wrote the marker) survives reopen and reindex. The handle is
    /// poisoned until reopen.
    Unproven,
}

/// A failed [`Store::seal_reporting`]: the error, and what became of the batch.
#[derive(Debug)]
pub struct SealFailure {
    pub error: StoreError,
    /// `None` when the seal was refused before anything was appended: the batch is still open,
    /// as it was. Else [`Rollback::Confirmed`] or [`Rollback::Unproven`].
    pub rollback: Option<Rollback>,
}

/// A held batch not yet sealed: where its first data frame is, and the kind and hash of each of
/// its frames, in order.
struct OpenBatch {
    start: Location,
    frames: Vec<(u8, Hash)>,
}

/// The refusal of a step that would make the index durable, or read the log as a whole, while a
/// held batch is open.
pub(crate) fn batch_open(what: &str) -> StoreError {
    StoreError::Refused(format!("a held batch is open: seal it {what}"))
}

/// The `.rdy` and the `.rdy/store` a writer opened, by identity (D-BHHAH). A store outside the
/// project layout (`<root>/.rdy/store`) binds nothing: it has no project to lose.
struct Bound {
    rdy: PathBuf,
    rdy_id: FileId,
    store: PathBuf,
    store_id: FileId,
}

impl Bound {
    /// The identities of the project whose store is at `dir`; `None` for a store that is not at
    /// `<root>/.rdy/store`, and for one whose identities cannot be read.
    fn of(dir: &Path) -> Option<Bound> {
        let store = std::path::absolute(dir).ok()?;
        let rdy = store.parent()?.to_path_buf();
        if store.file_name()? != crate::layout::STORE_DIR || rdy.file_name()? != ".rdy" {
            return None;
        }
        Some(Bound {
            rdy_id: FileId::lstat(&rdy).ok()?,
            store_id: FileId::lstat(&store).ok()?,
            rdy,
            store,
        })
    }

    /// Whether both still stand as they did at open.
    fn holds(&self) -> bool {
        matches!(
            (FileId::lstat(&self.rdy), FileId::lstat(&self.store)),
            (Ok(rdy), Ok(store)) if rdy == self.rdy_id && store == self.store_id
        )
    }
}

/// The refusal of a write by a writer whose project's `.rdy` or store is no longer the one it
/// opened (D-BHHAH): an I/O error, as every refusal of a store that cannot be written is.
fn lost_error(dir: &Path) -> StoreError {
    StoreError::Io(std::io::Error::other(format!(
        "the project's .rdy or its store at {} was removed, moved or replaced since this writer opened it; the write is refused and this writer stops",
        dir.display()
    )))
}

/// The error of every write after a failed write that could not be rolled back.
fn poisoned_error() -> StoreError {
    StoreError::Io(std::io::Error::other(
        "an earlier failed write could not be rolled back; reopen the store",
    ))
}

/// One frame of the log read by its location ([`StoreReader::frame_at`]), as
/// [`StoreReader::for_each_record_from`] hands it out: `Dropped` when the index's active mask
/// holds it, else `Present`. The kind is the frame's raw kind (`crate::codec`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameAt {
    Present { kind: u8, hash: Hash },
    Dropped { kind: u8, hash: Hash },
}

impl FrameAt {
    /// The frame's raw kind.
    pub fn kind(&self) -> u8 {
        match self {
            FrameAt::Present { kind, .. } | FrameAt::Dropped { kind, .. } => *kind,
        }
    }

    /// The frame's hash.
    pub fn hash(&self) -> Hash {
        match self {
            FrameAt::Present { hash, .. } | FrameAt::Dropped { hash, .. } => *hash,
        }
    }

    /// Whether an applied removal dropped the frame's payload.
    pub fn dropped(&self) -> bool {
        matches!(self, FrameAt::Dropped { .. })
    }
}

thread_local! {
    /// The log frames this thread's readers read, while a test counts them.
    static FRAME_READS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// For tests (r6702): runs `f` and returns what it returns with the log frames the readers on
/// this thread read while it ran: each frame read by its location (`frame_at`, an object read)
/// and each frame a walk of the log visits (`for_each_frame_from`, `for_each_record_from`).
#[doc(hidden)]
pub fn count_frame_reads_for_tests<R>(f: impl FnOnce() -> R) -> (R, u64) {
    let was = FRAME_READS.replace(Some(0));
    let out = f();
    let counted = FRAME_READS.replace(was).unwrap_or(0);
    (out, counted)
}

/// Notes one frame read while a test counts them.
pub(crate) fn count_frame_read() {
    FRAME_READS.with(|c| {
        if let Some(n) = c.get() {
            c.set(Some(n + 1));
        }
    });
}

/// The holes of the active spans `spans` (from the index), for a hole-aware walk.
pub(crate) fn holes_of(
    spans: &BTreeMap<Location, crate::index::ActiveSpan>,
) -> crate::segment::Holes {
    spans
        .iter()
        .map(|(loc, s)| {
            (
                *loc,
                crate::segment::Hole {
                    kind: s.span.kind,
                    hash: s.span.hash,
                    len: s.span.len,
                },
            )
        })
        .collect()
}

impl Deref for Store {
    type Target = StoreReader;

    fn deref(&self) -> &StoreReader {
        self.reader.as_ref().expect("the store is open until close")
    }
}

/// The start of the log.
const ORIGIN: Location = Location {
    segment: 0,
    offset: 0,
};

/// A view's head and the included set the walk gave at it (chain1).
pub(crate) type CachedSet = (Hash, Arc<Vec<Hash>>);

/// The included sets the store's readers keep, by view name: at most
/// [`StoreReader::INCLUDED_SETS_MAX`] names, the least recently read dropped first. A dropped
/// name's next read walks back to a checkpoint, as a read under no cache does, and gives the
/// same set: the bound changes no result, only how far a read walks.
#[derive(Default)]
struct IncludedSets {
    /// Each kept name's set and the tick of its last read or write.
    by_name: HashMap<String, (CachedSet, u64)>,
    /// The last tick given.
    tick: u64,
}

impl IncludedSets {
    fn tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// The set of view `name`, if kept; a read makes it the most recently read.
    fn get(&mut self, name: &str) -> Option<CachedSet> {
        let now = self.tick();
        let (set, at) = self.by_name.get_mut(name)?;
        *at = now;
        Some(set.clone())
    }

    /// Keeps `set` as view `name`'s, then drops the least recently read names past the bound.
    fn put(&mut self, name: &str, set: CachedSet) {
        let now = self.tick();
        match self.by_name.get_mut(name) {
            Some(kept) => *kept = (set, now),
            None => {
                self.by_name.insert(name.to_string(), (set, now));
            }
        }
        while self.by_name.len() > StoreReader::INCLUDED_SETS_MAX {
            let Some(oldest) = self
                .by_name
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(n, _)| n.clone())
            else {
                break;
            };
            self.by_name.remove(&oldest);
        }
    }

    fn clear(&mut self) {
        self.by_name.clear();
    }
}

/// How an index open went: the index, its acknowledged boundary (None if it has none yet), whether
/// it was set aside and replaced by an empty one, and whether redb repaired it.
struct OpenedIndex {
    /// None while an outdated index's replacement is pending ([`replace_outdated_index`]).
    index: Option<Index>,
    acked: Option<Location>,
    /// The index is outdated: it is still in place, closed, and `acked` is its boundary. The open
    /// replaces it once the log has opened against that boundary.
    replace_pending: bool,
    rebuilt: bool,
    repaired: bool,
}

/// Opens the index, verifies its integrity and reads its acknowledged boundary. `unclean` says the
/// `index.open` sentinel was present: the last process died with the store open.
///
/// - Damage is an error, a panic (redb can panic on a corrupt page), or a file redb reports as not
///   clean when the last close was clean. It is renamed to `index.redb.damaged-<n>` and replaced
///   by an empty one, which the caller rebuilds from the log; the boundary is then unknown.
/// - A clean file an earlier rdy wrote, which lacks a table this rdy reads, is no damage: it is
///   zeroed and removed ([`replace_outdated_index`]) and replaced by an empty one, which the
///   caller rebuilds from the log. No quarantine file is left. The replacement is deferred
///   (`replace_pending`): the file stays until the log has opened against its boundary, which
///   is returned as `acked`.
/// - Anything else is a rollback: a clean file, or any file after a kill, where redb discarding
///   its non-durable commits is expected. Its last durable commit never covers an unacknowledged
///   frame, so it is trusted and the caller catches it up from its `indexed_upto`.
///
/// What redb 4.3 actually reports (final review; pinned by the index test
/// `kill1_redb_repairs_a_copy_of_a_live_index_at_open_and_then_reports_it_clean`): a killed file
/// is repaired at open (the repair callback fires) and `check_integrity` then returns clean, so a
/// kill takes the trusted arm through `clean`. Damage shows up as an error or a panic: a sweep of
/// 10,895 single-byte flips gave neither a kill nor damage as `Ok(clean == false)`. The
/// `Ok(clean == false)` arm, the only one the sentinel decides, is therefore defensive and
/// unobserved; the sentinel is reported (`unclean_shutdown`), not decisive, with redb 4.3.
///
/// A file another live database holds (a `StoreReader` that outlived its store keeps the index
/// open) is neither: the open is refused as `HeldByReader(dir)` and the file left alone.
fn open_index(dir: &Path, unclean: bool) -> Result<OpenedIndex, StoreError> {
    let path = dir.join("index.redb");
    let opened = std::panic::catch_unwind(|| {
        Index::open_checked_or_outdated(&path).and_then(|c| match c {
            Checked::Index(c) => {
                let acked = c.index.acknowledged()?;
                Ok(Err((c, acked)))
            }
            Checked::Outdated(_, acked) => Ok(Ok(acked)),
        })
    })
    .unwrap_or_else(|_| Err(StoreError::Db("index panicked while opening".into())));
    let opened = match opened {
        Ok(Ok(acked)) => {
            // the file is closed and stays in place: the open replaces it after the log opens
            // against `acked`, so a refused open leaves it as the floor of the next one
            return Ok(OpenedIndex {
                index: None,
                acked,
                replace_pending: true,
                rebuilt: true,
                repaired: false,
            });
        }
        Ok(Err(c)) => Ok(c),
        Err(e) => Err(e),
    };
    match opened {
        Ok((c, acked)) if c.clean || unclean => Ok(OpenedIndex {
            repaired: !c.clean || c.repaired_at_open,
            index: Some(c.index),
            acked,
            replace_pending: false,
            rebuilt: false,
        }),
        Ok((c, _)) => {
            drop(c); // close the file before it is renamed
            rebuild_index(&path, true)
        }
        Err(StoreError::HeldByReader(_)) => Err(StoreError::HeldByReader(dir.to_path_buf())),
        Err(_) => rebuild_index(&path, false),
    }
}

/// The floor the read-only open of the store at `dir` reads its log with: the `indexed_upto`
/// the writable open would trust ([`open_index`]), read without writing to the source. The
/// source index is copied into `scratch` (the open's private directory) and checked there, so
/// redb may repair the copy as it would repair the source; the copy is removed before this
/// returns. As in the writable open, a missing index, one that does not open, and one whose
/// check found damage while no sentinel says the store was open give no floor (the writable
/// open rebuilds those).
fn read_only_floor(
    dir: &Path,
    unclean: bool,
    scratch: &Path,
) -> Result<Option<Location>, StoreError> {
    let source = dir.join("index.redb");
    if !source.exists() {
        return Ok(None);
    }
    let copy = scratch.join("floor.redb");
    std::fs::copy(&source, &copy)?;
    let opened = std::panic::catch_unwind(|| {
        Index::open_checked(&copy).and_then(|c| Ok((c.clean, c.index.acknowledged()?)))
    })
    .unwrap_or_else(|_| Err(StoreError::Db("index panicked while opening".into())));
    remove_if_present(&copy)?;
    Ok(match opened {
        Ok((clean, acked)) if clean || unclean => acked,
        _ => None,
    })
}

/// Replaces an index an earlier rdy wrote, which lacks a table this rdy reads, with an empty
/// one that the caller rebuilds from the log. The index is derived (D-WWAK7), so it is not set
/// aside as damage and leaves no quarantine file: it takes the name of a replaced index kept for
/// zeroing and is zeroed and removed as [`erase_leftovers`] does, since it may hold text a
/// removal erased (D-6H0ZX). A kill in between leaves that name, which the next open zeroes.
///
/// Residual kill window (FAC-1171): a kill after this replacement and before the rebuilt index's
/// first durable commit leaves an empty index, so the next open has no acknowledged floor.
fn replace_outdated_index(dir: &Path, path: &Path) -> Result<Index, StoreError> {
    // the open's `erase_leftovers` ran under this lock, so the first kept name is free
    std::fs::rename(
        path,
        path.with_file_name(format!("index.redb{}", crate::index::ERASE_SUFFIX)),
    )?;
    erase_leftovers(dir)?;
    Index::open(path)
}

/// seg1: the index acknowledged frames the log no longer holds. Rebuilding the index from this
/// log would silently roll canon back (spec §5.10: nothing is deleted).
fn missing_acked(segments: &Path, upto: Location, end: Location) -> StoreError {
    let missing = if upto.segment > end.segment {
        end.segment + 1
    } else {
        end.segment
    };
    StoreError::MissingFrames {
        segment: seg_path(segments, missing),
        detail: format!(
            "the index acknowledges writes up to segment {} offset {}, but the log ends at segment {} offset {}",
            upto.segment, upto.offset, end.segment, end.offset
        ),
    }
}

/// Sets the damaged index aside and opens an empty one.
fn rebuild_index(path: &Path, repaired: bool) -> Result<OpenedIndex, StoreError> {
    set_aside(path)?;
    Ok(OpenedIndex {
        index: Some(Index::open(path)?),
        replace_pending: false,
        acked: None,
        rebuilt: true,
        repaired,
    })
}

/// Zeroes, syncs and removes every replaced index file a removal kept by a second name
/// (`index.redb.erase`, `index.redb.erase-<n>`; `Index::erase_on_close`) that a kill or a
/// failed zeroing left behind, then syncs `dir`. The caller holds the lock. A kill before the
/// rename leaves `index.redb` on the same file: it is the old index too, and is zeroed (the open
/// then rebuilds it from the log as damage). A name that is not a regular file, or a file with
/// another link, is not rdy's own copy: it is left as it is, and logged. The links are read on
/// the handle that zeroes, so a file swapped in after the name was read is judged too (ruling
/// task-7 Round 3, N3). A leftover that cannot be zeroed or removed refuses the open, and the
/// error names it (N5).
fn erase_leftovers(dir: &Path) -> Result<(), StoreError> {
    let index = dir.join("index.redb");
    let mut removed = false;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !crate::index::is_erase_name("index.redb", &name) {
            continue;
        }
        let path = dir.join(&name);
        let refused = |e: std::io::Error| {
            StoreError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "{} is a replaced index file kept for zeroing, and it could not be zeroed and removed: {e}",
                    path.display()
                ),
            ))
        };
        let not_ours = || {
            notice(&format!(
                "rdy: {} is not a file rdy kept for zeroing, so it was left as it is",
                path.display()
            ))
        };
        // a link, or a name that is not a regular file, is never opened
        if !std::fs::symlink_metadata(&path)
            .map_err(refused)?
            .file_type()
            .is_file()
        {
            not_ours();
            continue;
        }
        leftover_checked(&path);
        let f = crate::pio::open_no_follow(OpenOptions::new().read(true).write(true), &path)
            .map_err(refused)?;
        let meta = f.metadata().map_err(refused)?;
        let links = crate::fileid::links_of(&f, &path).map_err(refused)?;
        let shared_with_index = links == 2
            && crate::fileid::FileId::lstat(&index).ok()
                == Some(crate::fileid::FileId::of_open(&f, &path).map_err(refused)?);
        if !meta.is_file() || !(links == 1 || shared_with_index) {
            not_ours();
            continue;
        }
        fsutil::zero_open_file(&f, &path).map_err(refused)?;
        drop(f);
        std::fs::remove_file(&path).map_err(refused)?;
        removed = true;
    }
    if removed {
        fsutil::sync_dir(dir)?;
    }
    Ok(())
}

/// Removes the file at `path`; a file that is not there is no error.
fn remove_if_present(path: &Path) -> Result<(), StoreError> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Whether a reindex zeroes the index it replaces: a removal's always does, and so does one of an
/// index whose `erase_due` mark is set (`due`).
/// A mark that cannot be read counts as set: rdy zeroes rather than skips (ruling task-7 Round 3,
/// N2).
fn erase_old_due(erase_old: bool, due: Result<bool, StoreError>) -> bool {
    erase_old || due.unwrap_or(true)
}

/// The test hook [`on_leftover_checked_for_tests`] sets.
type LeftoverHook = std::sync::Arc<dyn Fn(&Path) + Send + Sync>;

static LEFTOVER_HOOK: Mutex<Option<LeftoverHook>> = Mutex::new(None);

/// Test hook: while the returned guard lives, `erase_leftovers` calls `f` with each leftover's
/// path after it reads the name and before it opens the file (any thread), so a test can swap
/// the file in between.
#[doc(hidden)]
pub fn on_leftover_checked_for_tests(
    f: impl Fn(&Path) + Send + Sync + 'static,
) -> LeftoverHookGuard {
    *LEFTOVER_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(f));
    LeftoverHookGuard(())
}

/// The guard of [`on_leftover_checked_for_tests`]; dropping it removes the hook.
#[doc(hidden)]
pub struct LeftoverHookGuard(());

impl Drop for LeftoverHookGuard {
    fn drop(&mut self) {
        *LEFTOVER_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

fn leftover_checked(path: &Path) {
    let hook = LEFTOVER_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(f) = hook {
        f(path);
    }
}

/// Moves `path` to the first free `<path>.damaged-<n>`, never overwriting an existing file.
fn set_aside(path: &Path) -> Result<(), StoreError> {
    for n in 0u32.. {
        let mut name = path.file_name().expect("index file name").to_os_string();
        name.push(format!(".damaged-{n}"));
        match std::fs::hard_link(path, path.with_file_name(name)) {
            Ok(()) => {
                std::fs::remove_file(path)?;
                fsutil::sync_dir(path.parent().expect("store dir"))?;
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    unreachable!("u32 suffixes exhausted")
}

/// The error for a failed `try_lock` on the store's lock file: only `WouldBlock` (another process
/// holds the lock) is `Locked`; anything else (e.g. a file system without locking) is I/O.
pub fn lock_error(dir: &Path, e: std::fs::TryLockError) -> StoreError {
    match e {
        std::fs::TryLockError::WouldBlock => StoreError::Locked(dir.to_path_buf()),
        std::fs::TryLockError::Error(e) => StoreError::Io(std::io::Error::new(
            e.kind(),
            format!("cannot lock {}: {e}", dir.join("lock").display()),
        )),
    }
}

/// A store's lock file, exclusively locked. Dropping it releases the lock explicitly: the lock
/// belongs to the open file description, which a child process spawned by another thread shares
/// until it execs, so leaving the release to the close would keep the store locked after it is
/// closed, and a reopen in this process would fail as `Locked`.
pub(crate) struct HeldLock(File);

impl HeldLock {
    /// Takes `file`'s exclusive lock without waiting; another holder is `Locked` (lock1).
    pub(crate) fn take(file: File, dir: &Path) -> Result<HeldLock, StoreError> {
        file.try_lock().map_err(|e| lock_error(dir, e))?;
        Ok(HeldLock(file))
    }
}

/// The lock of a store directory, held (lock1). An open store holds one; a caller can take one
/// first and give it to [`Store::open_locked`], so no other process opens the store between
/// the two (a load holds it from after the rename of its store until the load ends). The lock
/// is released when the last holder drops it.
#[derive(Clone)]
pub struct StoreLock(Arc<HeldLock>);

impl StoreLock {
    /// Creates `dir/lock` if missing and takes its lock without waiting; another holder is
    /// `Locked`.
    pub fn take(dir: &Path) -> Result<StoreLock, StoreError> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("lock"))?;
        Ok(StoreLock(Arc::new(HeldLock::take(file, dir)?)))
    }

    /// Takes the exclusive lock of the existing `dir/lock` without waiting, as [`StoreLock::take`]
    /// does, and never creates the file: a read-only open writes nothing in its source store. A
    /// missing lock file is `ReadOnlyNoLock`; another holder is `Locked`.
    pub fn take_existing(dir: &Path) -> Result<StoreLock, StoreError> {
        let file = match OpenOptions::new().read(true).open(dir.join("lock")) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::ReadOnlyNoLock);
            }
            Err(e) => return Err(e.into()),
        };
        Ok(StoreLock(Arc::new(HeldLock::take(file, dir)?)))
    }

    /// Closes the lock file, when this is its last holder. Otherwise gives the lock back.
    pub(crate) fn close(self) -> Result<(), StoreLock> {
        match Arc::try_unwrap(self.0) {
            Ok(held) => {
                drop(held);
                Ok(())
            }
            Err(shared) => Err(StoreLock(shared)),
        }
    }

    /// Whether this is the lock of the store at `dir`: the held file is the file at `dir/lock`.
    /// A store directory renamed after the lock was taken keeps its lock.
    pub(crate) fn guards(&self, dir: &Path) -> bool {
        matches!(
            (FileId::of_file(&self.0.0), FileId::lstat(&dir.join("lock"))),
            (Ok(a), Ok(b)) if a == b
        )
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Test-only fault injection (see `fail_next_index_apply`).
#[derive(Default)]
struct Faults {
    index_apply: bool,
    /// The index update of the write after this many more successful writes fails.
    index_apply_after: Option<u32>,
    rollback: bool,
    checkpoint: bool,
    /// The next replay fails before it indexes this frame (counting from 0).
    replay_after: Option<u64>,
    /// Called by a take before it reads and appends each new record, with the records appended
    /// so far (`on_take_append_for_tests`).
    take_append: Option<Box<dyn FnMut(u64) + Send>>,
}

/// Frames for one `write`: `(kind, payload)` pairs, in write order.
pub(crate) type Frames = Vec<(u8, Vec<u8>)>;

/// What [`Store::first_use`] made of a batch: its items, the merged manifest it activates, if
/// any, and whether `FORMAT` was rewritten for it.
type FirstUse = (Frames, Option<StoreFeatures>, bool);

pub(crate) fn encode<T: Serialize>(v: &T) -> Vec<u8> {
    postcard::to_allocvec(v).expect("postcard encoding of an in-memory value cannot fail")
}

/// Checks one chunk of blob `h` against the length `put_blob` cuts there, with `left` bytes of
/// the blob still due: every chunk but the last is a full chunk. Returns the bytes due after it;
/// any other length is `Decode` (`blob {h} has a chunk of {len} bytes where {want} are due`).
/// The one rule a blob read, the fsck and a holder's take keep.
pub fn check_chunk_len(h: &Hash, left: u64, len: u64) -> Result<u64, StoreError> {
    let want = left.min(CHUNK as u64);
    if len != want {
        return Err(StoreError::Decode(format!(
            "blob {h} has a chunk of {len} bytes where {want} are due"
        )));
    }
    Ok(left - want)
}

pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
    postcard::from_bytes(bytes).map_err(|e| StoreError::Decode(e.to_string()))
}

/// The single code path that turns a log frame into index entries, used both live and when rebuilding.
/// `r` resolves what a plan entry reads of earlier objects: the store and the frames of the pass
/// before this one, which it then notes.
fn entries_for_frame(
    kind: u8,
    hash: Hash,
    loc: Location,
    payload: &[u8],
    r: &mut Resolver<'_>,
) -> Result<Vec<IndexEntry>, StoreError> {
    entries_for_checked_frame(kind, hash, loc, payload, r, None)
}

/// [`entries_for_frame`] of a frame whose index link count a batch check of its exact bytes
/// found (`checked`, keyed by the frame's raw kind and hash, `take_batch::IndexLinks`): that
/// count stands for [`links_entry`]'s decode. Every other entry is read from the frame as
/// [`entries_for_frame`] reads it.
fn entries_for_checked_frame(
    kind: u8,
    hash: Hash,
    loc: Location,
    payload: &[u8],
    r: &mut Resolver<'_>,
    checked: Option<u64>,
) -> Result<Vec<IndexEntry>, StoreError> {
    let out = frame_entries(kind, hash, loc, payload, r, checked)?;
    r.note(crate::codec::logical_kind(kind), hash, loc)?;
    Ok(out)
}

/// The places `frames` take when one batch of them is appended at `end` of a log whose
/// segments hold `segment_max` bytes, with their hashes: as `SegmentLog::append_batch` places
/// them. The segment rolls only before the batch, when the frames and a marker would not fit
/// in the current one. The write of a prepared batch checks that the log placed its frames
/// here ([`Store::apply_prepared_write`]).
fn place_batch(
    end: Location,
    segment_max: u64,
    frames: &[(u8, Vec<u8>)],
) -> Result<Vec<(Location, Hash)>, StoreError> {
    if frames.iter().any(|(_, p)| p.len() > u32::MAX as usize) {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "payload too large",
        )));
    }
    let size: u64 = frames
        .iter()
        .map(|(_, p)| crate::segment::HEADER + p.len() as u64)
        .sum::<u64>()
        + crate::segment::HEADER
        + crate::segment::MARKER_MAX;
    let mut at = end;
    if at.offset > 0 && at.offset + size > segment_max {
        at = Location {
            segment: at.segment + 1,
            offset: 0,
        };
    }
    let mut out = Vec::with_capacity(frames.len());
    for (_, payload) in frames {
        out.push((at, Hash::of(payload)));
        at.offset += crate::segment::HEADER + payload.len() as u64;
    }
    Ok(out)
}

/// What a prepared batch's index pass reads of earlier objects: the store through `reader`, and
/// the batch's own frames, which are not in the log yet, from memory at the places they will
/// take. A frame's bytes are the ones its append writes, so the pass derives the rows the
/// append's own pass derives.
struct PendingHeld<'a> {
    reader: &'a StoreReader,
    frames: BTreeMap<Location, (u8, &'a [u8], Hash)>,
}

impl Held for PendingHeld<'_> {
    fn block_id(&self, v: &Hash) -> Result<Option<BlockId>, StoreError> {
        Held::block_id(self.reader, v)
    }

    fn block_id_at(&self, loc: Location, v: &Hash) -> Result<Option<BlockId>, StoreError> {
        match self.frames.get(&loc) {
            Some((raw, payload, found))
                if found == v && crate::codec::logical_kind(*raw) == kinds::BLOCK =>
            {
                Ok(
                    crate::codec::decode_record::<rdy_model::Block>(*raw, payload)
                        .ok()
                        .map(|b| b.id),
                )
            }
            Some(_) => Held::block_id(self.reader, v),
            None => Held::block_id_at(self.reader, loc, v),
        }
    }

    fn landing_at(&self, l: &Hash) -> Result<Option<Location>, StoreError> {
        Held::landing_at(self.reader, l)
    }
}

/// The index entries of `frames`, appended at `placed`, in order: each read against `held` (the
/// store and the batch's frames) and the frames before it. `checked` holds the index link
/// counts a batch check of the frames' exact bytes found, by raw kind and hash.
fn placed_entries_with(
    held: &dyn Held,
    frames: &[(u8, Vec<u8>)],
    placed: &[(Location, Hash)],
    checked: Option<&crate::take_batch::IndexLinks>,
) -> Result<Vec<IndexEntry>, StoreError> {
    let mut r = Resolver::new(held);
    let mut redo = BatchRedo::default();
    let derive: crate::plan::Derive<'_> =
        &|r, f| frame_entries(f.kind, f.hash, f.loc, f.payload, r, f.checked);
    let mut out = vec![];
    for ((kind, payload), (at, hash)) in frames.iter().zip(placed) {
        let checked = checked.and_then(|c| c.get(&(*kind, *hash)).copied());
        let es = entries_for_checked_frame(*kind, *hash, *at, payload, &mut r, checked)?;
        redo.take(&r, es, &mut out, *kind, *hash, *at, payload, checked)?;
        let logical = crate::codec::logical_kind(*kind);
        redo.on_noted(&r, logical, hash, &mut out, derive)?;
    }
    redo.finish(&r, &mut out, derive)?;
    Ok(out)
}

/// The ref update frames of `refs`, logged at `at`: each takes `at` with its offset counted
/// up by its place in `refs` (a ref's `at` names the write, not a frame).
fn ref_items_at(at: Location, refs: Vec<(String, Vec<u8>)>) -> Vec<(u8, Vec<u8>)> {
    refs.into_iter()
        .enumerate()
        .map(|(i, (name, value))| {
            let at = Location {
                segment: at.segment,
                offset: at.offset + i as u64,
            };
            (kinds::REF_UPDATE, encode(&RefUpdate { name, value, at }))
        })
        .collect()
}

/// `items` with what `index` already holds left out, and the hash of every item (kind1: by
/// kind and hash; a ref update or a transition record is never left out).
fn dedupe_in(index: &Index, items: Vec<(u8, Vec<u8>)>) -> Result<(Vec<Hash>, Frames), StoreError> {
    let mut hashes = Vec::with_capacity(items.len());
    let mut batch = Vec::with_capacity(items.len());
    let mut seen = BTreeSet::new();
    for (kind, payload) in items {
        let hash = Hash::of(&payload);
        hashes.push(hash);
        // kind1: dedupe by (kind, hash); the same bytes under another kind are another
        // object. A ref update or a transition record is never deduped: two batches may log
        // the same bytes.
        let logical = crate::codec::logical_kind(kind);
        if logical != kinds::REF_UPDATE
            && logical != kinds::TRANSITION
            && (seen.contains(&(logical, hash)) || index.typed(logical, &hash)?.is_some())
        {
            continue;
        }
        seen.insert((logical, hash));
        batch.push((kind, payload));
    }
    Ok((hashes, batch))
}

/// The feature manifest a batch of `items` activates over `current` (D-WWAK7), if it uses a
/// feature `current` lacks, and the items with its `meta/store_features` ref (logged at `at`)
/// joined: the pure part of [`Store::first_use`]. `mode` is the store's.
fn first_use_items(
    current: &StoreFeatures,
    mode: StoreMode,
    mut items: Frames,
    how: RefWrite,
    at: Location,
) -> Result<(Frames, Option<StoreFeatures>), StoreError> {
    let mut needed: Vec<format::StoreFeature> = vec![];
    for (raw, payload) in &items {
        let kind = crate::codec::logical_kind(*raw);
        // a holder's first `hub_canon` ref activates the feature in its batch (D-DZDB7)
        if kind == kinds::REF_UPDATE
            && how == RefWrite::Move
            && mode == StoreMode::Holder
            && !current.has(format::FEATURE_HUB_CANON)
            && crate::holder::decode_ref(payload)
                .is_some_and(|u| crate::hub_canon::is_hub_ref(&u.name))
        {
            let f = format::registered(format::FEATURE_HUB_CANON);
            if !needed.contains(&f) {
                needed.push(f);
            }
        }
        // a project's first `meta/sync/` ref activates `sync_state` in its batch (D-3RSCW)
        if kind == kinds::REF_UPDATE
            && matches!(how, RefWrite::Sync | RefWrite::Take)
            && mode == StoreMode::Project
            && !current.has(format::FEATURE_SYNC_STATE)
            && crate::holder::decode_ref(payload)
                .is_some_and(|u| crate::sync_state::is_sync_ref(&u.name))
        {
            let f = format::registered(format::FEATURE_SYNC_STATE);
            if !needed.contains(&f) {
                needed.push(f);
            }
        }
        if kind == kinds::REF_UPDATE || kind == kinds::BATCH_COMMIT {
            continue;
        }
        for f in format::required_features(*raw, payload) {
            if !current.has(&f.name) && !needed.contains(&f) {
                needed.push(f);
            }
        }
    }
    if needed.is_empty() {
        return Ok((items, None));
    }
    let merged = current.merged(&needed);
    // the merged manifest keeps the manifest's bounds, or nothing changes
    merged.validate_written().map_err(|e| e.store_error())?;
    items.extend(ref_items_at(
        at,
        vec![(format::REF_STORE_FEATURES.into(), merged.to_json())],
    ));
    Ok((items, Some(merged)))
}

/// Where a move's batch is prepared ([`prepare_write`]): the log end its frames follow, the
/// segment size, and the store's features and mode.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WriteBase {
    pub(crate) end: Location,
    pub(crate) segment_max: u64,
    pub(crate) features: StoreFeatures,
    pub(crate) mode: StoreMode,
}

impl WriteBase {
    /// The base of a reader of a store at rest: the log ends where the index does, and the
    /// segments hold the store's default size.
    pub(crate) fn of_reader(reader: &StoreReader, end: Location) -> Result<WriteBase, StoreError> {
        Ok(WriteBase {
            end,
            segment_max: SEGMENT_MAX,
            features: reader.store_features()?,
            mode: reader.mode()?,
        })
    }
}

/// A move's batch, computed over a reader with no write (D-ZNZZK): the frames the write
/// appends (the pushed objects the store lacks, the move's refs, and the features ref of a
/// first use), the place each takes after `base.end`, the index entries of those frames, and
/// the features the batch activates. [`Store::apply_prepared_write`] writes exactly it.
pub(crate) struct PreparedWrite {
    pub(crate) base: WriteBase,
    pub(crate) frames: Frames,
    pub(crate) places: Vec<(Location, Hash)>,
    pub(crate) entries: Vec<IndexEntry>,
    pub(crate) activated: Option<StoreFeatures>,
}

impl std::fmt::Debug for PreparedWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedWrite")
            .field("base", &self.base)
            .field("frames", &self.frames.len())
            .field("places", &self.places)
            .field("entries", &self.entries.len())
            .field("activated", &self.activated)
            .finish()
    }
}

/// Prepares a move's write of `records` and `refs` over `reader` at `base`: the checks of a
/// move's write (`Store::write_move`), in its order, then its frames, their places and their
/// index entries, with no write. `links` holds the index link counts a batch check of the
/// records' exact bytes found.
pub(crate) fn prepare_write(
    reader: &StoreReader,
    base: WriteBase,
    records: Frames,
    refs: Vec<(String, Vec<u8>)>,
    links: Option<crate::take_batch::IndexLinks>,
) -> Result<PreparedWrite, StoreError> {
    let mut items = records;
    items.extend(ref_items_at(base.end, refs));
    crate::redaction::refuse_redaction_kinds(&items)?;
    // a store whose failed write could not be rolled back takes no write
    if reader.shared.poisoned.load(Ordering::Acquire) {
        return Err(if reader.shared.pending.load(Ordering::Acquire) {
            StoreError::RedactionPending
        } else {
            poisoned_error()
        });
    }
    crate::holder::check_ref_writes(base.mode, &items, RefWrite::Move, |k, h| {
        reader.has_kind(k, h)
    })?;
    crate::holder::refuse_upgrade_writes(&items, RefWrite::Move)?;
    reader.refuse_removed(&items)?;
    reader.check_new_signatures(&items)?;
    let (items, activated) =
        first_use_items(&base.features, base.mode, items, RefWrite::Move, base.end)?;
    // an apply seals only through `seal_apply_batch`
    if items
        .iter()
        .any(|(k, _)| crate::codec::logical_kind(*k) == kinds::REDACTION_APPLY)
    {
        return Err(StoreError::Refused(
            "a redaction apply seals only through the checked apply writer".into(),
        ));
    }
    let (_, frames) = dedupe_in(reader.index(), items)?;
    let places = place_batch(base.end, base.segment_max, &frames)?;
    let held = PendingHeld {
        reader,
        frames: frames
            .iter()
            .zip(&places)
            .map(|((raw, payload), (at, hash))| (*at, (*raw, &payload[..], *hash)))
            .collect(),
    };
    let entries = placed_entries_with(&held, &frames, &places, links.as_ref())?;
    drop(held);
    Ok(PreparedWrite {
        base,
        frames,
        places,
        entries,
        activated,
    })
}

/// The entry of a CHANGE at `at` whose links record its writer's briefing (O3): the first one
/// starts the rule that a stable change carries one. None for a change that records none.
pub(crate) fn briefed_entry(links: &rdy_model::ChangeLinks, at: Location) -> Option<IndexEntry> {
    links
        .briefing
        .is_some()
        .then_some(IndexEntry::BriefedChange { at })
}

/// The entry of CHANGE `change` whose links name the change it replays (`replayed_from`, a pull
/// or a view replay): a landing that carries it lands that source too (D-QCE8M). None for a
/// change that replays none.
pub(crate) fn replay_entry(links: &rdy_model::ChangeLinks, change: Hash) -> Option<IndexEntry> {
    links
        .replayed_from
        .map(|source| IndexEntry::Replay { change, source })
}

/// The entry of the ASSESSMENT `hash` at `at`, split as `o`: the version it assesses. Its body
/// is read with the bounded decoder (an assessment's lists may come from another store); one
/// that does not decode is `record <hash> (kind 25): <reason>`.
pub(crate) fn assessment_entry(
    hash: Hash,
    at: Location,
    o: &crate::codec::ObjectBytes<'_>,
) -> Result<IndexEntry, StoreError> {
    // the wire layout reads both encodings (repo links: a foreign part or a deviation row)
    let a: rdy_model::assessment::AssessmentV2 = crate::codec::decode_bounded_split(o)
        .map_err(|e| crate::carried_records::refusal(&hash, kinds::ASSESSMENT, &e.to_string()))?;
    Ok(IndexEntry::AssessmentProposal {
        proposal: a.proposal,
        assessment: hash,
        at,
    })
}

/// The entry of the DISPUTE `hash` at `at`, split as `o`: the landing it disputes. Its body is
/// read with the bounded decoder (a dispute may come from another store); one that does not
/// decode is `record <hash> (kind 26): <reason>`.
pub(crate) fn dispute_entry(
    hash: Hash,
    at: Location,
    o: &crate::codec::ObjectBytes<'_>,
) -> Result<IndexEntry, StoreError> {
    let d: rdy_model::dispute::Dispute = crate::codec::decode_bounded_split(o)
        .map_err(|e| crate::carried_records::refusal(&hash, kinds::DISPUTE, &e.to_string()))?;
    Ok(IndexEntry::DisputeLanding {
        landing: d.landing,
        dispute: hash,
        at,
    })
}

/// The entry of the DISPUTE_RESOLUTION `hash` at `at`, split as `o`: the dispute it resolves,
/// read as [`dispute_entry`] reads a dispute (`record <hash> (kind 27): <reason>`).
pub(crate) fn resolution_entry(
    hash: Hash,
    at: Location,
    o: &crate::codec::ObjectBytes<'_>,
) -> Result<IndexEntry, StoreError> {
    let r: rdy_model::dispute::DisputeResolution =
        crate::codec::decode_bounded_split(o).map_err(|e| {
            crate::carried_records::refusal(&hash, kinds::DISPUTE_RESOLUTION, &e.to_string())
        })?;
    Ok(IndexEntry::DisputeResolved {
        dispute: r.dispute,
        resolution: hash,
        at,
    })
}

/// The object links of the present frame of raw kind `raw` and stored payload `payload`, as the
/// holder check counts them (`portable_refs_of` over the stored frame), for the holder's edge
/// count (TASK-2340); None for a kind that is not portable or has no links. A frame whose links
/// do not decode counts none: the holder check refuses it as damage, never as a bound. The count
/// follows no feature (a landing counts its `state`); a holder under `snapshot_delta` takes the
/// SNAPSHOT edges back off (`Index::holder_counts_under`).
pub(crate) fn links_entry(raw: u8, hash: Hash, payload: &[u8]) -> Option<IndexEntry> {
    let kind = crate::codec::logical_kind(raw);
    if !crate::object_refs::is_portable(kind) || kind == kinds::BLOB_CHUNK {
        return None;
    }
    crate::take_batch::count_index_link_decode();
    let links = crate::object_refs::portable_refs_of(
        &crate::format::StoreFeatures::of(vec![]),
        raw,
        payload,
    )
    .ok()?
    .len() as u64;
    (links > 0).then_some(IndexEntry::Links { kind, hash, links })
}

/// [`links_entry`] of a frame of raw kind `raw` and hash `hash` whose link count `links` a
/// batch check of its exact bytes found (`sync_stream::CheckedFrame::index_links`): the same
/// entry, with no decode.
fn checked_links_entry(raw: u8, hash: Hash, links: u64) -> Option<IndexEntry> {
    let kind = crate::codec::logical_kind(raw);
    if !crate::object_refs::is_portable(kind) || kind == kinds::BLOB_CHUNK {
        return None;
    }
    (links > 0).then_some(IndexEntry::Links { kind, hash, links })
}

/// `entries_for_frame` before the frame is noted; `checked` is the frame's checked index link
/// count, if a batch check found one ([`entries_for_checked_frame`]).
fn frame_entries(
    kind: u8,
    hash: Hash,
    loc: Location,
    payload: &[u8],
    r: &Resolver<'_>,
    checked: Option<u64>,
) -> Result<Vec<IndexEntry>, StoreError> {
    if kind == kinds::BATCH_COMMIT {
        // a marker is neither an object nor a dedupe candidate
        return Ok(vec![]);
    }
    // the logical kind and the body of the frame's encoding (`crate::codec`): an index, a
    // dependency and a redaction identity know objects by their logical kind
    let o = crate::codec::split_stored(kind, payload)?;
    let links = match checked {
        Some(n) => checked_links_entry(kind, hash, n),
        None => links_entry(kind, hash, payload),
    };
    let (kind, payload) = (o.kind, o.body);
    let mut out = vec![IndexEntry::Object { kind, hash, loc }];
    out.extend(links);
    match kind {
        kinds::CHANGE => {
            let change: Change = crate::codec::decode_split(&o)?;
            out.extend(briefed_entry(&change.links, loc));
            out.extend(replay_entry(&change.links, hash));
            for op in &change.ops {
                match op {
                    Op::Create { block } | Op::Update { block, .. } => {
                        out.push(IndexEntry::Producer {
                            version: block.version_hash(),
                            change: hash,
                        });
                    }
                    Op::Delete { id, .. } => out.push(IndexEntry::Deleted {
                        block: id.clone(),
                        change: hash,
                    }),
                }
            }
        }
        kinds::REF_UPDATE => {
            let r: RefUpdate = decode(payload)?;
            out.push(IndexEntry::Ref(r.name, r.value));
        }
        kinds::VIEW_OP => {
            let op: ViewOp = decode(payload)?;
            out.push(IndexEntry::ViewOp {
                view: op.view,
                op: hash,
            });
        }
        kinds::LANDING => {
            let rec: LandingRecord = crate::codec::decode_split(&o)?;
            out.push(IndexEntry::LandingDepth {
                landing: hash,
                prev: rec.prev,
            });
            // the landed rows follow canon: its ref's move reads what this landing carries
            out.push(IndexEntry::LandingCarries {
                landing: hash,
                prev: rec.prev,
                changes: rec.changes,
            });
        }
        kinds::SIGNATURE => {
            // the bounded decoder only: a record that does not decode is damage
            let g = crate::signature::decode_stored(&hash, payload)?;
            out.push(IndexEntry::Signature {
                subject: g.subject,
                signature: hash,
            });
        }
        kinds::REDACTION => {
            // a request of any encoding: a cited version target has its own
            let r: rdy_model::Redaction = crate::codec::decode_split(&o)?;
            out.push(crate::redaction::request_entry_of(hash, &r));
        }
        kinds::REDACTION_APPLY => out.push(crate::redaction::apply_entry(hash, loc, payload)?),
        kinds::TRANSITION => {
            // through the codec's wire type, which reads every encoding: a delivered move or a
            // cited target takes encoding 1 (`crate::codec`)
            let rec: TransitionsV1 = crate::codec::decode_split(&o)?;
            out.extend(
                rec.resolved
                    .iter()
                    .map(|t| IndexEntry::TensionShut { id: t.tension }),
            );
            out.extend(rec.opened.iter().map(|t| IndexEntry::TensionOpen {
                id: t.tension,
                record: hash,
            }));
            out.extend(
                rec.gone
                    .iter()
                    .map(|m| IndexEntry::SuspectShut { key: m.key() }),
            );
            out.extend(rec.new.iter().map(|m| IndexEntry::SuspectOpen {
                key: m.key(),
                record: hash,
            }));
            out.extend(crate::plan::transition_entries(&rec, loc));
        }
        kinds::ASSESSMENT => out.push(assessment_entry(hash, loc, &o)?),
        kinds::DISPUTE => out.push(dispute_entry(hash, loc, &o)?),
        kinds::DISPUTE_RESOLUTION => out.push(resolution_entry(hash, loc, &o)?),
        kinds::ANSWER => out.extend(crate::plan::answer_entries(hash, loc, payload, r)?),
        kinds::PLAN => out.extend(crate::plan::plan_entries(hash, loc, o.version, payload, r)?),
        kinds::SNAPSHOT_DELTA => out.push(snapshot_delta_entry(hash, loc, &o)?),
        _ => {}
    }
    Ok(out)
}

/// The entry of the SNAPSHOT_DELTA `hash` at `at`, split as `o`: the landing it records, from the
/// frame alone. Its body is read with the bounded decoder (a delta may come from another store);
/// one that does not decode is `record <hash> (kind 30): <reason>`.
pub(crate) fn snapshot_delta_entry(
    hash: Hash,
    at: Location,
    o: &crate::codec::ObjectBytes<'_>,
) -> Result<IndexEntry, StoreError> {
    let d: rdy_model::SnapshotDelta = crate::codec::decode_bounded_split(o).map_err(|e| {
        crate::carried_records::refusal(&hash, kinds::SNAPSHOT_DELTA, &e.to_string())
    })?;
    Ok(IndexEntry::SnapshotDelta {
        landing: d.landing,
        delta: hash,
        at,
    })
}

/// What a replay's plan entries read of earlier objects: the index being built and the log, with
/// its authorized holes (a removed block version's id is its residue's).
struct ReplayHeld<'a> {
    index: &'a Index,
    log: &'a SegmentLog,
    auth: &'a crate::redaction_io::Authorization,
}

impl Held for ReplayHeld<'_> {
    fn block_id(&self, v: &Hash) -> Result<Option<BlockId>, StoreError> {
        match self.index.typed(kinds::BLOCK, v)? {
            Some(loc) => self.block_id_at(loc, v),
            None => Ok(None),
        }
    }

    fn block_id_at(&self, loc: Location, v: &Hash) -> Result<Option<BlockId>, StoreError> {
        if let Some(span) = self.auth.spans.get(&loc) {
            return Ok(
                match span.residue.and_then(|r| self.auth.residues.get(&r)) {
                    Some(rdy_model::redaction::RedactionResidue::Block(b)) => Some(b.id.clone()),
                    _ => None,
                },
            );
        }
        Ok(match self.log.read_hashed(loc) {
            Ok((raw, found, payload))
                if found == *v && crate::codec::logical_kind(raw) == kinds::BLOCK =>
            {
                crate::codec::decode_record::<Block>(raw, &payload)
                    .ok()
                    .map(|b| b.id)
            }
            _ => None,
        })
    }

    fn landing_at(&self, l: &Hash) -> Result<Option<Location>, StoreError> {
        self.index.typed(kinds::LANDING, l)
    }
}

/// The live [`NoticeCapture`]s: each one's id, expected texts and the notices it took.
type NoticeCaptures = Vec<(u64, Vec<String>, Vec<String>)>;

static NOTICE_CAPTURES: Mutex<NoticeCaptures> = Mutex::new(Vec::new());
/// How many [`NoticeCapture`]s are live, so a store with none never takes the lock.
static NOTICE_CAPTURING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Writes one notice a library cannot return (the store's failed close in `Drop`, the MCP
/// server's failed republish after a panic) to stderr, unless a live [`NoticeCapture`] expects
/// it. A write whose error is dropped, not the print macro: that panics when stderr is closed,
/// and a panic in Drop during an unwind aborts the process.
pub fn notice(text: &str) {
    use std::io::Write as _;
    if NOTICE_CAPTURING.load(Ordering::SeqCst) > 0
        && let Ok(mut all) = NOTICE_CAPTURES.lock()
    {
        for (_, expected, taken) in all.iter_mut() {
            if expected.iter().any(|e| text.contains(e.as_str())) {
                taken.push(text.to_string());
                return;
            }
        }
    }
    let _ = writeln!(std::io::stderr(), "{text}");
}

/// Test hook: while the returned capture lives, a [`notice`] (any thread) that holds one of
/// `expected` (a fault test's store directory, say) goes to it instead of stderr, so the test
/// asserts the notice it provokes and every unexpected notice stays visible.
#[doc(hidden)]
pub fn capture_notices_for_tests(expected: &[&str]) -> NoticeCapture {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    NOTICE_CAPTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((id, expected.iter().map(|e| e.to_string()).collect(), vec![]));
    NOTICE_CAPTURING.fetch_add(1, Ordering::SeqCst);
    NoticeCapture { id }
}

/// The store notices a test expects ([`capture_notices_for_tests`]); dropping it ends the
/// capture.
#[doc(hidden)]
pub struct NoticeCapture {
    id: u64,
}

impl NoticeCapture {
    /// The notices taken so far, in order.
    pub fn notices(&self) -> Vec<String> {
        NOTICE_CAPTURES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(id, _, _)| *id == self.id)
            .map(|(_, _, taken)| taken.clone())
            .unwrap_or_default()
    }
}

impl Drop for NoticeCapture {
    fn drop(&mut self) {
        NOTICE_CAPTURES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(id, _, _)| *id != self.id);
        NOTICE_CAPTURING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Test hook: runs `f` (a drop, say) while the unclean-close notices of the stores at or under
/// `dir` go to the test instead of stderr, and returns them in order. Panics if one of them is
/// not an unclean-close notice of such a store. Every other notice stays visible.
#[doc(hidden)]
pub fn unclean_closes_for_tests(dir: &Path, f: impl FnOnce()) -> Vec<String> {
    let at = format!("rdy: the store at {}", dir.display());
    let capture = capture_notices_for_tests(&[&at]);
    f();
    let taken = capture.notices();
    for n in &taken {
        assert!(
            n.starts_with(&at)
                && n.contains(" did not close cleanly (")
                && n.ends_with("); the next open catches its index up from the log"),
            "{n}"
        );
    }
    taken
}

/// Test hook: drops `store`, whose close a fault test expects to fail (a poisoned store, say),
/// and returns the one notice that failure gives, which goes to the test instead of stderr
/// ([`unclean_closes_for_tests`]). Panics unless the drop gives exactly one.
#[doc(hidden)]
pub fn drop_unclean_for_tests(store: Store) -> String {
    let dir = store.dir.clone();
    let mut taken = unclean_closes_for_tests(&dir, || drop(store));
    assert_eq!(
        taken.len(),
        1,
        "one unclean-close notice of {} was expected: {taken:?}",
        dir.display()
    );
    taken.remove(0)
}

/// The notice of a store at `dir` whose close failed with `e`.
fn unclean_close_notice(dir: &Path, e: &StoreError) -> String {
    format!(
        "rdy: the store at {} did not close cleanly ({e}); the next open catches its index up from the log",
        dir.display()
    )
}

impl Drop for Store {
    /// Closes the store as `close` does. A failure leaves the sentinel, so the next open catches
    /// up; it cannot be returned from here, so it is a [`notice`] on stderr.
    fn drop(&mut self) {
        if let Err(e) = self.close_once() {
            notice(&unclean_close_notice(&self.dir, &e));
        }
    }
}

/// What the opened log's first sealed batch set: its mode and where it ends, read from the
/// origin to the first marker.
fn read_creation(log: &SegmentLog) -> Result<Creation, StoreError> {
    let mut first = FirstBatch::default();
    let walked = log.for_each_view(ORIGIN, |_, v, next| {
        match first.frame(v.kind, v.payload, next) {
            Ok(true) => Err(Walk::Done),
            Ok(false) => Ok(()),
            Err(e) => Err(Walk::Failed(e)),
        }
    });
    match walked {
        Ok(()) | Err(Walk::Done) => Ok(first.creation(log.end())),
        Err(Walk::Failed(e)) => Err(e),
    }
}

/// The features of the last sealed `meta/store_features` ref of the store at `dir`, read from
/// its segments with no lock and no writer; None when there is none or it is not a valid
/// manifest.
fn sealed_log_features(dir: &Path) -> Result<Option<StoreFeatures>, StoreError> {
    let value = crate::segment::sealed_ref_value(
        &dir.join("segments"),
        format::REF_STORE_FEATURES,
        format::MAX_MANIFEST_BYTES,
    )?;
    Ok(value.and_then(|v| StoreFeatures::parse(&v).ok()))
}

/// The store access of `features`, which permit reads only: the first feature by name that
/// this rdy does not register and whose class is read-only (a valid manifest is sorted by name).
fn read_only_access(features: &StoreFeatures) -> Access {
    let known = format::registered_features();
    let f = features
        .features
        .iter()
        .find(|f| {
            f.class == format::FeatureClass::ReadOnlyCompatible
                && !known.iter().any(|k| k.name == f.name)
        })
        .expect("a read-only manifest has an unknown read-only feature");
    Access::ReadOnly {
        feature: f.name.clone(),
        required_rdy: f.required_rdy.clone(),
    }
}

/// The refusal (E_STORE_FORMAT) of a read-only open whose log holds a sealed upgrade to
/// `features` that its `FORMAT` mirror does not show yet: the newer rdy that started it must
/// finish it. It names the highest `required_rdy` among the features this rdy does not know.
pub(crate) fn unfinished_upgrade(features: &StoreFeatures) -> StoreError {
    let known = format::registered_features();
    let version = |v: &str| -> Vec<u32> { v.split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    let required = features
        .features
        .iter()
        .filter(|f| !known.iter().any(|k| k.name == f.name))
        .map(|f| f.required_rdy.as_str())
        .max_by_key(|v| version(v))
        .unwrap_or(format::FEATURE_REQUIRED_RDY);
    StoreError::Format {
        message: "the store has an upgrade a newer rdy started and did not finish".into(),
        fix: format!("open the project with rdy {required} or later to finish the upgrade"),
    }
}

/// The upgrade plan of the closed store at `dir`: with this rdy's steps, or with `registry`'s
/// (a test hook's).
fn plan_upgrade(
    dir: &Path,
    registry: Option<&[crate::upgrade::UpgradeStep]>,
) -> Result<crate::upgrade::UpgradePlan, StoreError> {
    match registry {
        None => crate::upgrade::inspect(dir),
        Some(r) => crate::upgrade::inspect_with_registry_for_tests(dir, r),
    }
}

/// Applies `plan` to the store at `dir` under `lock`: with this rdy's steps, or with
/// `registry`'s (a test hook's).
fn apply_upgrade(
    dir: &Path,
    lock: &StoreLock,
    plan: &crate::upgrade::UpgradePlan,
    registry: Option<&[crate::upgrade::UpgradeStep]>,
) -> Result<crate::upgrade::UpgradeReport, StoreError> {
    match registry {
        None => crate::upgrade::apply_locked(dir, lock, plan),
        Some(r) => crate::upgrade::apply_locked_with_registry_for_tests(dir, lock, plan, r),
    }
}

/// What a new store's first sealed batch names (`Store::create_holder_with_origins`,
/// `Store::create_fork_project`): its mode, its repo id, and the fork origins it counts, in the
/// order they are written. A project fork's store names none: its take writes them.
#[derive(Clone, Copy)]
struct NewStore<'a> {
    mode: StoreMode,
    repo_id: RepoId,
    origins: &'a [crate::meta::Origin],
}

/// The words that name a new store of `mode` in [`already_exists`].
fn what_store(mode: StoreMode) -> &'static str {
    match mode {
        StoreMode::Holder => "a holder",
        StoreMode::Project => "a project fork",
    }
}

/// The refusal of a holder's or a fork project's creation where a store, or anything else,
/// already is. `what` names the store: `a holder` or `a project fork`.
fn already_exists(dir: &Path, what: &str) -> StoreError {
    StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "{} already holds something: {what} is created only in an empty directory",
            dir.display()
        ),
    ))
}

/// Frames a catch-up applies to the index in one commit.
pub const CATCH_UP_CHUNK: usize = 1000;

/// The most frames a replay reads past a batch's first frame that waits for a later BLOCK or
/// LANDING of its batch (`crate::plan::BatchRedo`) before that frame's rows are given: the
/// commit waits for them, so a crash never leaves a frame's rows out of an index that marks it
/// read. A holder check reads at most `check_holder::MAX_OBJECTS` objects and a take carries
/// at most as many, so no batch a move or a take writes comes near it; and the batch's append
/// held all its rows at once. Past it the replay fails and names the batch.
pub const MAX_REPLAY_WAIT_FRAMES: u64 = 1 << 20;

thread_local! {
    /// A test's smaller [`CATCH_UP_CHUNK`] and [`MAX_REPLAY_WAIT_FRAMES`], on this thread.
    static REPLAY_LIMITS: std::cell::Cell<Option<(usize, u64)>> =
        const { std::cell::Cell::new(None) };
    /// This thread's replay counts: the most frames read while a frame waited, then the frames
    /// read and the commits made since the last wait ended.
    static REPLAY_COUNTS: std::cell::Cell<(u64, u64, u64)> =
        const { std::cell::Cell::new((0, 0, 0)) };
}

/// Sets this thread's replay chunk and wait cap for a test, until the guard drops.
#[doc(hidden)]
pub fn replay_limits_for_tests(chunk: usize, wait: u64) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            REPLAY_LIMITS.with(|c| c.set(None));
        }
    }
    REPLAY_LIMITS.with(|c| c.set(Some((chunk, wait))));
    REPLAY_COUNTS.with(|c| c.set((0, 0, 0)));
    Reset
}

/// This thread's replay counts since the last [`replay_limits_for_tests`]: the most frames
/// read while a frame waited, then the frames read and the commits made since the last wait
/// ended.
#[doc(hidden)]
pub fn replay_counts_for_tests() -> (u64, u64, u64) {
    REPLAY_COUNTS.with(std::cell::Cell::get)
}

/// What a catch-up replayed: frames read and index commits made.
#[derive(Default)]
struct CatchUp {
    frames: u64,
    commits: u32,
}

/// Replays the frames of `log` from `from` to its end into `index`, applying their entries every
/// `CATCH_UP_CHUNK` frames, so it never holds more than one chunk. The commits are not durable.
/// `fail_after` is a test fault: the replay fails before it indexes that frame (counting from 0).
///
/// Every ref replayed meets the holder rules (`crate::holder::RefRules`) of the mode the log's
/// first batch set: `rules` are those of the log before `from` (`RefRules::of_log`), so a batch
/// that `from` cuts is judged whole at its marker.
fn replay_into(
    log: &SegmentLog,
    index: &Index,
    from: Location,
    fail_after: Option<u64>,
    mut rules: RefRules,
) -> Result<CatchUp, StoreError> {
    let end = log.end();
    let mut done = CatchUp::default();
    let mut entries = vec![];
    let mut in_chunk = 0usize;
    let auth = log.authorization();
    let held = ReplayHeld {
        index,
        log,
        auth: auth.as_ref(),
    };
    let mut r = Resolver::new(&held);
    let mut redo = BatchRedo::default();
    let derive: crate::plan::Derive<'_> =
        &|r, f| frame_entries(f.kind, f.hash, f.loc, f.payload, r, f.checked);
    let (chunk, cap) = REPLAY_LIMITS
        .with(std::cell::Cell::get)
        .unwrap_or((CATCH_UP_CHUNK, MAX_REPLAY_WAIT_FRAMES));
    // the batch being read, and how many of its frames were read while a frame waited
    let mut batch_start = from;
    let mut waited = 0u64;
    log.for_each_view(from, |loc, v, next| {
        if fail_after == Some(done.frames) {
            return Err(StoreError::Db("injected replay failure".into()));
        }
        rules.on_frame(loc, v.kind, v.payload)?;
        // the redaction rows come from the validated stream only: an apply the bootstrap did not
        // validate is never a row, and a removed payload's entries come from its residue
        if (v.kind == kinds::REDACTION_APPLY && !auth.holds_apply(loc))
            || (v.kind == kinds::REDACTION_CARRIED && !auth.holds_carried(loc))
        {
            return Err(StoreError::corrupt_at(loc));
        }
        entries.extend(match v.payload {
            // a carried record's rows are the validated record's: no live writer writes one, so
            // only the bootstrap of an open or a reindex makes them
            Some(_) if v.kind == kinds::REDACTION_CARRIED => vec![
                IndexEntry::Object {
                    kind: v.kind,
                    hash: v.hash,
                    loc,
                },
                auth.carried_entry_at(loc)
                    .ok_or_else(|| StoreError::corrupt_at(loc))?,
            ],
            // a request's spans are the log's own: a holder's come from its approvals
            // (a request of any encoding: a cited version target has its own)
            Some(payload) if crate::codec::logical_kind(v.kind) == kinds::REDACTION => {
                let mut e = vec![IndexEntry::Object {
                    kind: kinds::REDACTION,
                    hash: v.hash,
                    loc,
                }];
                e.extend(links_entry(v.kind, v.hash, payload));
                e.push(auth.request_entry(v.kind, v.hash, payload)?);
                e
            }
            // a foreign removal's proof record is an object only: never local history
            Some(_) if auth.foreign.is_proof_record(v.kind, loc) => {
                r.note(crate::codec::logical_kind(v.kind), v.hash, loc)?;
                auth.foreign
                    .frame_entries(v.kind, v.hash, loc)
                    .unwrap_or_default()
            }
            Some(payload) => {
                let es = entries_for_frame(v.kind, v.hash, loc, payload, &mut r)?;
                let mut out = vec![];
                redo.take(&r, es, &mut out, v.kind, v.hash, loc, payload, None)?;
                out
            }
            None => {
                r.note(crate::codec::logical_kind(v.kind), v.hash, loc)?;
                auth.entries_for_hole(v.kind, v.hash, loc)?
            }
        });
        // a kept frame's rows come just after the BLOCK or LANDING it waits for, or at its
        // batch's marker; while one waits, the commit waits
        let logical = crate::codec::logical_kind(v.kind);
        redo.on_noted(&r, logical, &v.hash, &mut entries, derive)?;
        if v.kind == kinds::BATCH_COMMIT {
            redo.finish(&r, &mut entries, derive)?;
            batch_start = next;
        }
        if redo.waiting() {
            waited += 1;
            REPLAY_COUNTS.with(|c| c.set((c.get().0.max(waited), 0, 0)));
            if waited > cap {
                return Err(StoreError::Refused(format!(
                    "the batch at segment {} offset {} holds a record that waits for an object \
                     more than {cap} frames later; the index cannot be built from it",
                    batch_start.segment, batch_start.offset
                )));
            }
        } else {
            waited = 0;
            REPLAY_COUNTS.with(|c| {
                let (p, f, n) = c.get();
                c.set((p, f + 1, n));
            });
        }
        done.frames += 1;
        in_chunk += 1;
        if in_chunk >= chunk && !redo.waiting() {
            REPLAY_COUNTS.with(|c| {
                let (p, f, n) = c.get();
                c.set((p, f, n + 1));
            });
            index.apply(&entries, next)?;
            done.commits += 1;
            entries.clear();
            r.clear();
            in_chunk = 0;
        }
        Ok::<(), StoreError>(())
    })?;
    // a batch past the log's last marker
    redo.finish(&r, &mut entries, derive)?;
    if in_chunk > 0 || done.commits == 0 {
        index.apply(&entries, end)?;
        done.commits += 1;
    }
    Ok(done)
}

/// Frames (data frames and batch markers) since the last checkpoint that make the next write
/// checkpoint.
pub const CHECKPOINT_FRAMES: u64 = 1000;
/// How long a store with index state not yet checkpointed sits without a write before
/// `checkpoint_if_idle` flushes it.
pub const CHECKPOINT_IDLE: Duration = Duration::from_secs(2);

impl Store {
    /// Creates a store, as `rdy init` does: in a directory that does not exist or is wholly
    /// empty, `FORMAT` is written first (the claim), then the log gets its format ref. A
    /// directory holding anything is never claimed: it is opened as `open` does, so a current-format
    /// store opens (an init retried after a crash) and anything else is refused.
    pub fn create(dir: &Path) -> Result<Store, StoreError> {
        crate::follower::refuse_follower(dir)?;
        let mut synced = match std::fs::symlink_metadata(dir) {
            Ok(m) if m.file_type().is_dir() => {
                if std::fs::read_dir(dir)?.next().is_some() {
                    return Store::open(dir);
                }
                vec![]
            }
            Ok(_) => return Store::open(dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // dur1: each directory created here is fsynced into its parent
                fsutil::create_dir_durable(dir)?
            }
            Err(e) => return Err(e.into()),
        };
        format::write_format_file(dir, &format::creation_baseline())?;
        synced.push(dir.to_path_buf());
        Store::open_current_format(dir, synced, None, None)
    }

    /// Creates a holder store (D-BPYN8) with repo id `repo_id`, in a directory that does not
    /// exist or is wholly empty; a directory holding anything is `StoreError::Io` of kind
    /// `AlreadyExists`, and nothing is written into it. The holder's first sealed batch holds its
    /// format, its repo id and its mode (`meta/store_mode` = `holder`), then a checkpoint makes
    /// the index durable. No origin is written. `FORMAT` is written last, so a crash before it
    /// leaves a directory that no open accepts, never a project: retry in a new directory. The
    /// store holds its lock as any open store does.
    pub fn create_holder(dir: &Path, repo_id: RepoId) -> Result<Store, StoreError> {
        Store::create_holder_with_origins(dir, repo_id, &[])
    }

    /// Creates a holder store as [`Store::create_holder`] does, and writes `origins` into its
    /// first sealed batch, after its mode, in the order given (D-HX6BX). A fork gives its
    /// source's counted origins oldest first, then its own origin last, which is then the
    /// current `meta/origin`. Only this batch supplies the origins a holder's lineage counts
    /// (`StoreReader::counted_fork_origins_before`). It creates only a fresh store: no take or
    /// upload reaches it. An empty `origins` writes no origin.
    pub fn create_holder_with_origins(
        dir: &Path,
        repo_id: RepoId,
        origins: &[crate::meta::Origin],
    ) -> Result<Store, StoreError> {
        crate::follower::refuse_follower(dir)?;
        let mut synced = match std::fs::symlink_metadata(dir) {
            Ok(m) if m.file_type().is_dir() && std::fs::read_dir(dir)?.next().is_none() => vec![],
            Ok(_) => return Err(already_exists(dir, what_store(StoreMode::Holder))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fsutil::create_dir_durable(dir)?,
            Err(e) => return Err(e.into()),
        };
        synced.push(dir.to_path_buf());
        let holder = NewStore {
            mode: StoreMode::Holder,
            repo_id,
            origins,
        };
        let mut store = Store::open_current_format(dir, synced, None, Some(holder))?;
        format::write_format_file(dir, &store.features)?;
        store.synced.push(dir.to_path_buf());
        Ok(store)
    }

    /// Creates a project store as [`Store::create`] does, with repo id `repo_id` and no origin:
    /// a project fork's store, before its take. The take's batch writes the fork's origins
    /// ([`Store::import_fork`]), so a removal it carries reads as fetched. The directory must
    /// not exist or be wholly empty (a directory holding anything is `StoreError::Io` of kind
    /// `AlreadyExists`). It creates only a fresh store.
    pub fn create_fork_project(dir: &Path, repo_id: RepoId) -> Result<Store, StoreError> {
        crate::follower::refuse_follower(dir)?;
        let mut synced = match std::fs::symlink_metadata(dir) {
            Ok(m) if m.file_type().is_dir() && std::fs::read_dir(dir)?.next().is_none() => vec![],
            Ok(_) => return Err(already_exists(dir, what_store(StoreMode::Project))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fsutil::create_dir_durable(dir)?,
            Err(e) => return Err(e.into()),
        };
        format::write_format_file(dir, &format::creation_baseline())?;
        synced.push(dir.to_path_buf());
        let project = NewStore {
            mode: StoreMode::Project,
            repo_id,
            origins: &[],
        };
        Store::open_current_format(dir, synced, None, Some(project))
    }

    /// Test hook: [`Store::create`] of a store that predates snapshot deltas, as an older rdy
    /// made it: its `FORMAT` and its first batch name [`format::legacy_baseline_features`], and
    /// it opens with no upgrade, so the writer's open does not activate the feature first. No
    /// CLI, MCP, config or environment path reaches it.
    #[doc(hidden)]
    pub fn create_legacy_for_tests(dir: &Path) -> Result<Store, StoreError> {
        crate::follower::refuse_follower(dir)?;
        let mut synced = fsutil::create_dir_durable(dir)?;
        format::write_format_file(dir, &format::legacy_baseline_features())?;
        synced.push(dir.to_path_buf());
        Store::open_current_format(dir, synced, None, None)
    }

    /// Opens an existing store with [`OpenPolicy::AutoUpgrade`]. Opening never creates or
    /// claims a store (fmt3): a path that is not a directory with a `FORMAT` file whose features
    /// this rdy may read is refused before anything in it is created, locked, opened or written.
    /// A store with an unknown read-only feature opens for reading only (D-WWAK7).
    pub fn open(dir: &Path) -> Result<Store, StoreError> {
        Store::open_with_policy(dir, OpenPolicy::AutoUpgrade)
    }

    /// Opens an existing store as [`Store::open`] does, with upgrade policy `policy`.
    pub fn open_with_policy(dir: &Path, policy: OpenPolicy) -> Result<Store, StoreError> {
        Store::open_policy(dir, None, policy, None)
    }

    /// Opens an existing store as [`Store::open`] does, under `lock`, which the caller took on
    /// this store's lock file and keeps. The store shares the lock while it is open; the lock is
    /// released only when the caller drops it too. A lock that is not this store's is `Locked`:
    /// the caller does not hold the store.
    pub fn open_locked(dir: &Path, lock: &StoreLock) -> Result<Store, StoreError> {
        Store::open_locked_with_policy(dir, lock, OpenPolicy::AutoUpgrade)
    }

    /// [`Store::open_locked`] with upgrade policy `policy`.
    pub fn open_locked_with_policy(
        dir: &Path,
        lock: &StoreLock,
        policy: OpenPolicy,
    ) -> Result<Store, StoreError> {
        Store::check_access(dir)?;
        if !lock.guards(dir) {
            return Err(StoreError::Locked(dir.to_path_buf()));
        }
        Store::open_policy(dir, Some(lock), policy, None)
    }

    /// Test hook: [`Store::open_with_policy`] with the upgrade steps `registry` in place of this
    /// rdy's, through the same open. No CLI, MCP, config or environment path reaches it.
    #[doc(hidden)]
    pub fn open_with_registry_for_tests(
        dir: &Path,
        policy: OpenPolicy,
        registry: &[crate::upgrade::UpgradeStep],
    ) -> Result<Store, StoreError> {
        Store::open_policy(dir, None, policy, Some(registry))
    }

    /// The open every policy shares. `registry` is None for this rdy's upgrade steps; only the
    /// test hooks pass one.
    ///
    /// - A store this rdy may only read opens through [`Store::open_read_only`]: it is never
    ///   upgraded.
    /// - `RequireCurrent` refuses a store with planned steps or a pending completion before
    ///   anything is written.
    /// - `AutoUpgrade` with planned steps takes the store lock (or uses `held`), plans again
    ///   and applies the plan (`crate::upgrade::apply_locked`), then opens the upgraded store
    ///   under that lock. The open accepts a `FORMAT` the last upgrade receipt explains, and the
    ///   store's completion stays pending ([`Store::upgrade_pending`]) for the engine.
    fn open_policy(
        dir: &Path,
        held: Option<&StoreLock>,
        policy: OpenPolicy,
        registry: Option<&[crate::upgrade::UpgradeStep]>,
    ) -> Result<Store, StoreError> {
        if let Access::ReadOnly {
            feature,
            required_rdy,
        } = Store::check_access(dir)?
        {
            return Store::open_read_only(
                dir,
                held.cloned(),
                Access::ReadOnly {
                    feature,
                    required_rdy,
                },
            );
        }
        // A format refusal of the planner keeps the open's own refusal: the open judges the
        // same store again, with its own text. An open that finds nothing to refuse returns
        // the planner's refusal, so a store whose plan could not be made never opens as
        // current. Every other refusal of the planner (a backup limit or file type, an invalid
        // registry, I/O) is the open's at once.
        // With no registered step there is nothing to plan, and with no upgrade backup named by
        // the manifest FORMAT mirrors no completion can be pending: the open's own checks then
        // give the planner's answers, so the sealed log is not walked on every open. A store
        // that may be pending is planned, so RequireCurrent refuses it before anything is
        // written.
        // So is a store whose FORMAT mirror no step applies to (for a reader, no required
        // step), with no completion pending: an always-registered step forces no walk on a
        // store that is already current. A test's registry is always planned.
        let writer = policy == OpenPolicy::AutoUpgrade;
        let (steps, required, pending) = match registry {
            None if crate::upgrade::current_without_walk(dir, writer) => (false, false, false),
            _ => match plan_upgrade(dir, registry) {
                // a pending completion this rdy cannot run (a read-only feature it does not
                // know): refused with the unfinished-upgrade text, before anything is written
                Ok(plan)
                    if plan.pending_check
                        && matches!(
                            format::check_features(&plan.from),
                            Ok(format::StoreAccess::ReadOnly)
                        ) =>
                {
                    return Err(unfinished_upgrade(&plan.from));
                }
                Ok(plan) => (
                    !plan.steps.is_empty(),
                    plan.requires_upgrade,
                    plan.pending_check,
                ),
                Err(planned @ StoreError::Format { .. }) => {
                    drop(Store::open_current_format_with(
                        dir,
                        vec![],
                        held.cloned(),
                        None,
                        false,
                    )?);
                    return Err(planned);
                }
                Err(e) => return Err(e),
            },
        };
        match policy {
            // a step readers do not require (the snapshot deltas) leaves the store readable as
            // it is: only a required step or a sealed upgrade's pending completion refuses
            OpenPolicy::RequireCurrent => {
                if required || pending {
                    return Err(StoreError::UpgradeRequired);
                }
                Store::open_current_format_with(dir, vec![], held.cloned(), None, false)
            }
            OpenPolicy::AutoUpgrade => {
                let lock = if !steps {
                    held.cloned()
                } else {
                    let lock = match held {
                        Some(lock) => lock.clone(),
                        None => StoreLock::take(dir)?, // lock1
                    };
                    // under the lock, the plan read before it is read again: another open may
                    // have applied it meanwhile, which leaves only its completion
                    let plan = plan_upgrade(dir, registry)?;
                    apply_upgrade(dir, &lock, &plan, registry)?;
                    Some(lock)
                };
                Store::open_current_format_with(dir, vec![], lock, None, true)
            }
        }
    }

    /// The current locked open ([`Store::open_locked`]) without an upgrade policy: the upgrade
    /// transaction's own open of the store it upgrades. It also opens a store whose `FORMAT`
    /// still mirrors the manifest before a sealed upgrade batch, when the log's last upgrade
    /// receipt explains the difference (its `from` is `FORMAT`'s hash, its `to` the log's): the
    /// upgrade's completion runs its checks on that store, then publishes `FORMAT`
    /// (`crate::upgrade::publish_checked`). `FORMAT` is never put back or published here.
    pub(crate) fn open_unupgraded_locked(
        dir: &Path,
        lock: &StoreLock,
    ) -> Result<Store, StoreError> {
        Store::check_existing(dir)?;
        if !lock.guards(dir) {
            return Err(StoreError::Locked(dir.to_path_buf()));
        }
        Store::open_current_format_with(dir, vec![], Some(lock.clone()), None, true)
    }

    /// Opens the follower at `dir` (D-AA4FD): it needs a valid mark and takes the store's
    /// exclusive lock. See [`Store::open_follower_locked`].
    pub fn open_follower(dir: &Path) -> Result<Store, StoreError> {
        crate::follower::require_mark(dir)?;
        Store::check_writable_store(dir)?;
        let lock = StoreLock::take(dir)?;
        Store::open_follower_locked(dir, &lock)
    }

    /// Opens the follower at `dir` under `lock`, as [`Store::open_locked`] borrows one. The mark
    /// is read again under the lock and checked against the log. The policy is
    /// `RequireCurrent`: a store that needs an upgrade is refused before anything is written.
    /// The open reads as a read-only store (no reconcile, first use or upgrade), rebuilds a
    /// derived index and finishes a removal the source's log authorized. It never cuts a valid
    /// suffix after the saved end: [`Store::follower_end`] names it.
    pub fn open_follower_locked(dir: &Path, lock: &StoreLock) -> Result<Store, StoreError> {
        if !lock.guards(dir) {
            return Err(StoreError::Locked(dir.to_path_buf()));
        }
        let mark = crate::follower::require_mark(dir)?;
        Store::check_writable_store(dir)?;
        // a follower reads its source's prefix as it is: an optional step never runs here, and
        // only a required one, or a pending completion, refuses the open
        if !crate::upgrade::current_without_walk(dir, false) {
            let plan = crate::upgrade::inspect_follower(dir)?;
            if plan.requires_upgrade || plan.pending_check {
                return Err(StoreError::UpgradeRequired);
            }
        }
        // no first batch for a store whose log holds none: its first open would write one
        if !crate::segment::log_has_marker(&dir.join("segments"))? {
            return Err(crate::follower::past_end(&mark, ORIGIN));
        }
        let store = Store::open_current_format_as(
            dir,
            vec![],
            Some(lock.clone()),
            None,
            false,
            Access::Follower {
                repo_id: mark.chain.repo_id,
            },
        )?;
        crate::follower::check_against_log(&store.log, &mark)?;
        Ok(store)
    }

    /// Whether this store may take a follow now: a follower, not poisoned, with no open batch.
    pub(crate) fn follow_ready(&self) -> Result<(), crate::follower::FollowError> {
        use crate::follower::{FollowError, FollowerFailure};
        if !matches!(self.shared.access, Access::Follower { .. }) {
            return Err(FollowError::Follower(FollowerFailure::NotFollower));
        }
        if self.poisoned {
            return Err(FollowError::Store(self.poisoned_err()));
        }
        if self.open.is_some() {
            return Err(FollowError::Store(batch_open("first")));
        }
        Ok(())
    }

    /// The writer guard (D-BHHAH): before an append, which may open a new segment by its path, the
    /// project's `.rdy` and `.rdy/store` must still be the ones this writer opened. When they are
    /// not, the write is refused, and so is every later one: the writer stops, so a late write
    /// never lands in another store's segments.
    fn check_bound(&self) -> Result<(), StoreError> {
        if self.lost.load(Ordering::Acquire) || self.bound.as_ref().is_some_and(|b| !b.holds()) {
            self.lost.store(true, Ordering::Release);
            return Err(lost_error(&self.dir));
        }
        Ok(())
    }

    /// Whether this writer found its project's `.rdy` or store removed, moved or replaced, and so
    /// refuses every write ([`Store::check_bound`]).
    pub fn writer_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
            || self
                .bound
                .as_ref()
                .is_some_and(|b| self.is_writable_handle() && !b.holds())
    }

    /// Whether this handle writes: a read-only store, a follower and a port's source do not.
    fn is_writable_handle(&self) -> bool {
        StoreReader::ensure_writable(self).is_ok()
    }

    /// Takes the project's root lock (D-BHHAH) and holds it until this handle drops. A store that
    /// is not at `<root>/.rdy/store`, one this handle may not write and one that holds it already
    /// take none. The lock is another process's (`Locked`) while a daemon or a writer of the
    /// project that has not ended holds it, whatever `.rdy` stands now. The engine calls this
    /// for each writable open of a project that is not a daemon's: a daemon takes the lock itself
    /// when it binds and holds it until its drain ends.
    pub fn hold_root_lock(&mut self) -> Result<(), StoreError> {
        if self._root.is_some() || !self.is_writable_handle() {
            return Ok(());
        }
        let Some(root) = self.bound.as_ref().and_then(|b| b.rdy.parent()) else {
            return Ok(());
        };
        match crate::root_lock::RootLock::try_take(&crate::root_lock::canonical_root(root)) {
            Ok(Some(lock)) => {
                self._root = Some(lock);
                Ok(())
            }
            Ok(None) => Err(StoreError::Locked(self.dir.clone())),
            Err(e) => Err(StoreError::Io(e)),
        }
    }

    /// Hands this handle the root lock `lock` that its opener took first (an init that takes it
    /// before it makes anything), to hold until the handle drops, as [`Store::hold_root_lock`]
    /// would. A handle that holds one already, or may not write, lets `lock` go.
    pub fn adopt_root_lock(&mut self, lock: crate::root_lock::RootLock) {
        if self._root.is_none() && self.is_writable_handle() {
            self._root = Some(lock);
        }
    }

    /// Whether a failed write or removal poisoned this store until a reopen.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Spends one checked increment (D-AA4FD): the batches the log lacks at their source places,
    /// then one sync, the `FORMAT` mirror of the source's manifest, the new authorization, the
    /// epoch before any erasure, each source-authorized erasure, and the derived index. It writes
    /// no local batch. `v` must be bound to this store's repo, mark and end (`SavedChain`).
    /// A failure in the append cuts only the unsealed tail: complete source batches stay, and a
    /// retry continues from the log's end. A failure after the append leaves the batches too;
    /// a failed erasure is `RedactionPending`, and a reopen finishes it. Neither the project's
    /// files nor the mark move here.
    pub fn follow_verified(
        &mut self,
        v: crate::follower::VerifiedIncrement,
    ) -> Result<crate::ingest::IngestReport, crate::follower::FollowError> {
        use crate::follower::{FollowError, FollowStep, FollowerFailure, follow_step};
        self.follow_ready()?;
        let bound = match (&self.shared.access, crate::follower::read_mark(&self.dir)?) {
            (Access::Follower { repo_id }, Some(mark)) => {
                *repo_id == v.repo() && v.binds(&mark, self.log.end())
            }
            _ => false,
        };
        if !bound {
            return Err(FollowError::Follower(FollowerFailure::SavedChain));
        }
        let rules = match self.creation.mode {
            StoreMode::Project => RefRules::new(self.creation),
            StoreMode::Holder => RefRules::of_log(
                self.segments(),
                &self.log.authorization().holes,
                self.creation,
                self.log.end(),
            )?,
        };
        let appended = crate::follower::ingest_verified(
            &mut self.log,
            &self.dir,
            &v,
            self.creation.mode,
            rules,
        );
        let appended = match appended {
            Ok(a) => a,
            Err((e, sealed)) => {
                if self.roll_back(sealed) {
                    let _ = self.log.sync();
                }
                return Err(e);
            }
        };
        if let Err(e) = self
            .log
            .sync()
            .and_then(|()| fsutil::sync_dir(&self.dir.join("segments")))
        {
            self.poison();
            return Err(FollowError::Store(e.into()));
        }
        follow_step(FollowStep::Synced);
        let auth = match self.creation.mode {
            StoreMode::Holder => crate::redaction_import::bootstrap_holder(self.log.readers()),
            StoreMode::Project => crate::redaction_io::bootstrap(self.log.readers()),
        }?;
        if let format::DumpStore::Features(m) = v.store() {
            if format::read_format_file(&self.dir)?.as_ref() != Some(m) {
                format::write_format_file(&self.dir, m)?;
                fsutil::sync_dir(&self.dir).map_err(StoreError::from)?;
            }
            self.features = m.clone();
        }
        let old = self.log.authorization();
        let removes = auth.applies.len() != old.applies.len()
            || auth.holes.len() != old.holes.len()
            || auth.carried.len() != old.carried.len();
        self.log.set_authorization(Arc::new(auth));
        if removes {
            if crate::redaction_io::hit(crate::redaction_io::Failpoint::AfterApplySync).is_err() {
                return Err(FollowError::Store(self.pending_failure()));
            }
            let Some(next) = self.shared.epoch.load(Ordering::Acquire).checked_add(1) else {
                return Err(FollowError::Store(self.pending_failure()));
            };
            self.advance_epoch(next);
            let rebuilt = match self.finish_erasing(false) {
                Ok((_, true)) => Ok(()),
                Ok((_, false)) => self.reindex_after_removal(),
                Err(e @ StoreError::RedactionCorrupt { .. }) => return Err(FollowError::Store(e)),
                Err(e) => Err(e),
            };
            if rebuilt.is_err() {
                return Err(FollowError::Store(self.pending_failure()));
            }
        } else {
            // a reopen that already holds these batches finished what they removed
            self.catch_up()?;
        }
        follow_step(FollowStep::Indexed);
        self.last_batch.clear();
        self.last_batch_end = self.log.end();
        Ok(crate::follower::report(appended, self.log.end()))
    }

    /// Replaces this follower's mark, after a finished follow: `mark` must hold against the log
    /// (its repo, end, batch marker and manifest). Durable when it returns. An ordinary store has
    /// none (`this store has no follower mark`).
    pub fn write_follow_mark(
        &mut self,
        mark: &crate::follower::FollowerMark,
    ) -> Result<(), StoreError> {
        if !matches!(self.shared.access, Access::Follower { .. }) {
            return Err(StoreError::FollowerMark(
                crate::error::FollowerMarkFailure::Missing,
            ));
        }
        crate::follower::check_against_log(&self.log, mark)?;
        crate::follower::write_mark(&self.dir, mark)
    }

    /// The end of this follower's log, which is past its mark's end after an interrupted follow.
    /// A store that is no follower has no follower end (`this store has no follower mark`).
    pub fn follower_end(&self) -> Result<Location, StoreError> {
        match self.shared.access {
            Access::Follower { .. } => Ok(self.log.end()),
            _ => Err(StoreError::FollowerMark(
                crate::error::FollowerMarkFailure::Missing,
            )),
        }
    }

    /// What this rdy may do with the store at `dir`, read before anything in it is created,
    /// locked, opened or written: [`Store::check_existing`], where a store this rdy may only
    /// read is `ReadOnly` with its first unknown read-only feature by name. The sealed log is
    /// the authority over a `FORMAT` that lists more than it (a first use whose batch never
    /// sealed). Reads only.
    fn check_access(dir: &Path) -> Result<Access, StoreError> {
        crate::follower::refuse_follower(dir)?;
        match std::fs::symlink_metadata(dir) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => return Err(format::other_build(dir, "is not a directory")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format::no_store(dir));
            }
            Err(e) => return Err(e.into()),
        }
        let Some(mirror) = format::read_format_file(dir)? else {
            return Err(format::other_build(dir, "has no FORMAT file"));
        };
        let judged = match format::check_features(&mirror) {
            Ok(format::StoreAccess::ReadWrite) => return Ok(Access::ReadWrite),
            first => match sealed_log_features(dir)? {
                Some(log) if log.is_subset_of(&mirror) => log,
                _ => {
                    first?;
                    mirror
                }
            },
        };
        Ok(match format::check_features(&judged)? {
            format::StoreAccess::ReadWrite => Access::ReadWrite,
            format::StoreAccess::ReadOnly => read_only_access(&judged),
        })
    }

    /// The checks a writable open makes before it creates, locks, opens or writes anything:
    /// `dir` is a directory with a `FORMAT` file whose features this rdy may write. A `FORMAT`
    /// that lists more than its sealed log (a first use whose batch never sealed) is judged by
    /// the sealed log's features, read from the segments. A store this rdy may only read is
    /// refused with the feature's required build. Reads only.
    pub fn check_existing(dir: &Path) -> Result<(), StoreError> {
        crate::follower::refuse_follower(dir)?;
        Store::check_writable_store(dir)
    }

    /// [`Store::check_existing`] past the follower refusal.
    fn check_writable_store(dir: &Path) -> Result<(), StoreError> {
        match std::fs::symlink_metadata(dir) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => return Err(format::other_build(dir, "is not a directory")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format::no_store(dir));
            }
            Err(e) => return Err(e.into()),
        }
        match format::read_format_file(dir)? {
            Some(f) => match format::check_writable(&f) {
                Ok(()) => Ok(()),
                // the sealed log is the authority: a FORMAT ahead of it (a first use whose batch
                // never sealed) does not refuse a log this rdy may write
                Err(refusal) => match sealed_log_features(dir)? {
                    Some(log) if log.is_subset_of(&f) => format::check_writable(&log),
                    _ => Err(refusal),
                },
            },
            None => Err(format::other_build(dir, "has no FORMAT file")),
        }
    }

    /// Opens a store whose `FORMAT` names the current store format (`STORE_FORMAT`). With
    /// `holder`, the log must be empty (`AlreadyExists` otherwise): its first batch makes the
    /// store of that mode, with that repo id and those origins.
    fn open_current_format(
        dir: &Path,
        synced: Vec<PathBuf>,
        held: Option<StoreLock>,
        holder: Option<NewStore<'_>>,
    ) -> Result<Store, StoreError> {
        Store::open_current_format_with(dir, synced, held, holder, false)
    }

    /// [`Store::open_current_format`]; with `upgrade_pending`, a `FORMAT` that the log's last
    /// upgrade receipt explains is accepted as it is ([`Store::open_unupgraded_locked`]).
    fn open_current_format_with(
        dir: &Path,
        synced: Vec<PathBuf>,
        held: Option<StoreLock>,
        holder: Option<NewStore<'_>>,
        upgrade_pending: bool,
    ) -> Result<Store, StoreError> {
        Store::open_current_format_as(
            dir,
            synced,
            held,
            holder,
            upgrade_pending,
            Access::ReadWrite,
        )
    }

    /// [`Store::open_current_format_with`] with the store's `access`, in force before the open
    /// can reach a writer.
    fn open_current_format_as(
        dir: &Path,
        mut synced: Vec<PathBuf>,
        held: Option<StoreLock>,
        holder: Option<NewStore<'_>>,
        upgrade_pending: bool,
        access: Access,
    ) -> Result<Store, StoreError> {
        let segments = dir.join("segments");
        // dur1: each directory created here is fsynced into its parent before any write is acked.
        // Only `segments` itself is created, never `dir`: a store removed after the check above
        // (a failed load takes its store back) is not made again by an open that raced it.
        match std::fs::create_dir(&segments) {
            Ok(()) => {
                fsutil::sync_dir(dir)?;
                synced.push(dir.to_path_buf());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let fresh = !dir.join("index.redb").exists() || !dir.join("lock").exists();
        let lock = match held {
            Some(lock) => lock,
            None => StoreLock::take(dir)?, // lock1
        };
        // A rebuild killed part way leaves its temp index (up to the size of the whole index).
        // The lock is held, so no rebuild is running: remove it. This is best effort: a temp
        // that cannot be removed costs only disk space, and the next reindex tries again.
        let _ = remove_if_present(&dir.join(INDEX_TMP));
        // a replaced index a kill (or a failed zeroing) left kept by name is zeroed and removed
        // before anything else reads the store (D-6H0ZX)
        erase_leftovers(dir)?;
        // the sentinel of a process that died with the store open
        let unclean = std::fs::symlink_metadata(dir.join(INDEX_OPEN_SENTINEL)).is_ok();
        // seg1: a gap in the segment numbers means acknowledged frames are missing
        if let Some((missing, later)) = find_gap(&segments)? {
            return Err(StoreError::MissingFrames {
                segment: seg_path(&segments, missing),
                detail: format!(
                    "{} exists but {} does not",
                    seg_path(&segments, later).display(),
                    seg_path(&segments, missing).display()
                ),
            });
        }
        // seg1: so does a sealed segment that does not end at a batch marker
        if let Some(seg) = find_unsealed(&segments)? {
            return Err(StoreError::MissingFrames {
                segment: seg_path(&segments, seg),
                detail: format!(
                    "{} does not end at a batch marker, but {} exists",
                    seg_path(&segments, seg).display(),
                    seg_path(&segments, seg + 1).display()
                ),
            });
        }
        // the index opens first: its indexed_upto is the acknowledged end of the log, which
        // tells the log which torn frames are an unacknowledged tail
        let OpenedIndex {
            index,
            acked,
            replace_pending,
            rebuilt: index_rebuilt,
            repaired: redb_repaired,
        } = open_index(dir, unclean)?;
        if fresh {
            // dur1: the new lock and index files' entries in the store directory
            fsutil::sync_dir(dir)?;
            synced.push(dir.to_path_buf());
        }
        // The log opens by the marker rule: the acknowledged boundary is the last valid batch
        // marker. The index's durable end is only the floor under which damage is refused, never
        // the boundary, because it lags the log.
        // two passes: the redaction bootstrap validates every apply from the log's own frames,
        // then the marker rule's scan hashes every payload but the authorized holes
        // the span map is read first (D-1ER84): the marker rule's scan hashes mapped payloads
        // through it. A follower reads it as a reader: it never writes or cuts the map.
        let map_mode = if matches!(access, Access::ReadWrite) {
            crate::dedup::MapOpen::Writable
        } else {
            crate::dedup::MapOpen::ReadOnly
        };
        let spans = Arc::new(RwLock::new(crate::dedup::SpanMap::load(dir, map_mode)?));
        let (log, mut quarantined) =
            SegmentLog::open_authorized(&segments, SEGMENT_MAX, acked, Arc::clone(&spans))?;
        let map_torn = {
            let map = spans.read().unwrap_or_else(|e| e.into_inner());
            map.check_sealed(log.end())?;
            quarantined.extend(map.quarantined().map(Path::to_path_buf));
            map.torn()
        };
        // an outdated index is replaced only now that the log has opened against its boundary;
        // the empty one starts with no boundary, so the check against the log's end is made here
        let index = match index {
            Some(index) => index,
            None => {
                debug_assert!(replace_pending);
                if let Some(upto) = acked
                    && upto > log.end()
                {
                    return Err(missing_acked(&segments, upto, log.end()));
                }
                replace_outdated_index(dir, &dir.join("index.redb"))?
            }
        };
        // the mode comes from the log's first batch, before any other ref is judged
        let creation = read_creation(&log)?;
        if let Some(n) = holder
            && log.end() != ORIGIN
        {
            return Err(already_exists(dir, what_store(n.mode)));
        }
        let report = OpenReport {
            quarantined,
            unclean_shutdown: unclean || map_torn,
            redb_repaired,
            index_rebuilt,
            ..OpenReport::default()
        };
        let shared = Arc::new(ReaderShared {
            dir: dir.to_path_buf(),
            segments: SegmentReader::open_with(&segments, Arc::clone(&spans)),
            sets: Mutex::new(IncludedSets::default()),
            frames_read: AtomicU64::new(0),
            refs_read: AtomicU64::new(0),
            kind_walks: AtomicU64::new(0),
            carried_frames_read: AtomicU64::new(0),
            maps: crate::snapshot::MapCache::new(),
            fold_held: AtomicBool::new(false),
            epoch: Arc::new(AtomicU64::new(0)),
            poisoned: AtomicBool::new(false),
            pending: AtomicBool::new(false),
            access,
            _hold: None,
        });
        let reader = StoreReader {
            index: Arc::new(index),
            log: LogView::live(&shared),
            shared,
            tracking: Arc::default(),
            epoch: 0,
            preview: None,
            full_history: false,
        };
        let mut store = Store {
            dir: dir.to_path_buf(),
            log,
            reader: Some(reader),
            _lock: lock,
            faults: Faults::default(),
            poisoned: false,
            synced,
            report,
            opened: false,
            pending: 0,
            last_write: Instant::now(),
            checkpoint_frames: CHECKPOINT_FRAMES,
            checkpoints: 0,
            checkpoint_error: None,
            writes: 0,
            last_batch: vec![],
            last_batch_end: ORIGIN,
            held: false,
            no_map_pass: false,
            segment_max: SEGMENT_MAX,
            open: None,
            stale_index: false,
            creation,
            features: format::legacy_baseline_features(),
            held_features: None,
            accept_pending: upgrade_pending,
            completion_pending: false,
            synced_unindexed: false,
            last_rollback: None,
            bound: Bound::of(dir),
            lost: AtomicBool::new(false),
            _root: None,
        };
        let (upto, end) = (store.index().indexed_upto()?, store.log.end());
        if upto > end {
            return Err(missing_acked(&segments, upto, end));
        }
        // the log's features are the store's: one this rdy may not write, or one FORMAT does not
        // list, is refused before the index moves
        if let Some(f) = store.features_ref()? {
            store.check_log_features(&f, false)?;
        }
        // the index's redaction rows must be the ones the log's validated records give: a
        // forged or forgotten row is rebuilt from the log, never trusted
        if store.ensure_redaction_index(upto)? {
            store.report.index_rebuilt = true;
        }
        // capacity counts an older rdy left behind the log (known issue 2309) are not damage:
        // the index was trusted above, so its acknowledged end stayed the log's floor, and it is
        // now rebuilt from the log. The old file is zeroed as a removal's reindex zeroes it, so
        // no text a pending removal erases (a cached drawing) survives in a kept copy
        // and so are landed rows an older rdy kept by its own rule after this rdy last wrote
        if store.index().counts_behind()? || store.index().landed_behind()? {
            store.reindex_after_removal()?;
            store.report.index_rebuilt = true;
        }
        let caught_up = store.catch_up()?;
        store.report.caught_up_frames = caught_up.frames;
        store.report.catch_up_commits = caught_up.commits;
        store.ensure_format(holder)?;
        // the index's mode and a holder's refs are the ones the log's first batch allows
        store.check_mode_against(store.creation)?;
        // an authorized removal finishes before any reader escapes this open
        store.finish_redactions_at_open()?;
        // A kill, a copy or a restore can keep an index whose cached drawings a removal meant to
        // erase. Any open, clean or unclean, whose index applied a removal since it was built
        // (its catch-up replayed the apply) runs the removal's reindex: a new index, and the old
        // file zeroed and synced before it goes, and the open reports the rebuild (D-6H0ZX;
        // ruling task-7 Round 2, F3, and Round 3, N4 and the mark at every open). Any other
        // unclean open empties the diagram cache in one durable commit (D-XM8MP rule 13a).
        if store.index().erase_due()? {
            store.reindex_after_removal()?;
            store.report.index_rebuilt = true;
        } else if store.report.unclean_shutdown {
            store.index().clear_diagrams()?;
        }
        // Losing this file to a power loss only costs a needless rebuild, so it is not synced.
        // It is only ever created, never opened: an existing one (a kill's, or a link planted
        // there) is left as it is, and nothing is followed or truncated.
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(INDEX_OPEN_SENTINEL))
        {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => {}
        }
        // the format batch a new store writes is not a write of the caller's
        store.last_batch.clear();
        store.last_batch_end = ORIGIN;
        store.opened = true;
        Ok(store)
    }

    /// Opens the store at `dir` as the source of a port (D-G4PZX), for reading only, whatever
    /// its features permit: the read-only open of [`Store::open_read_only`]. It never upgrades,
    /// reconciles or repairs the source, and no byte of the source store changes. A store this
    /// rdy cannot read, a follower and a missing store keep the ordinary open's refusals. Every
    /// write through the handle refuses (E_STORE_READ_ONLY, `StoreError::PortSource`).
    pub fn open_source_read_only(dir: &Path) -> Result<Store, StoreError> {
        Store::check_access(dir)?;
        Store::open_read_only(dir, None, Access::PortSource)
    }

    /// Opens the store at `dir`, whose features permit reads only (D-WWAK7), for reading only:
    /// no byte of the source store changes. It takes the existing lock file's exclusive lock
    /// without creating it (a missing one is `ReadOnlyNoLock`), or uses `held`, and every
    /// reader holds the lock until the last one drops, so no process writes or removes content
    /// beneath a read.
    ///
    /// The sealed log is read by the writable open's rules with no writer
    /// ([`SegmentLog::open_read_only`]): no sentinel, no quarantine, no cut, no `FORMAT`
    /// repair, no source index, no removal finished. An unacknowledged tail is ignored and
    /// reported as an unclean shutdown; damage an acknowledged batch follows is refused. The
    /// index is a private one in a temporary directory, built from the log by the replay every
    /// open uses, and removed when the last reader drops (or at once, when the replay fails).
    /// An authorized removal that has not finished is `RedactionPending` before the store is
    /// returned.
    ///
    /// `access` is what the open permits: `ReadOnly` with the store's first unknown read-only
    /// feature, or `PortSource` for [`Store::open_source_read_only`].
    fn open_read_only(
        dir: &Path,
        held: Option<StoreLock>,
        access: Access,
    ) -> Result<Store, StoreError> {
        let segments = dir.join("segments");
        let lock = match held {
            Some(lock) => lock,
            None => StoreLock::take_existing(dir)?,
        };
        if let Some((missing, later)) = find_gap(&segments)? {
            return Err(StoreError::MissingFrames {
                segment: seg_path(&segments, missing),
                detail: format!(
                    "{} exists but {} does not",
                    seg_path(&segments, later).display(),
                    seg_path(&segments, missing).display()
                ),
            });
        }
        if let Some(seg) = find_unsealed(&segments)? {
            return Err(StoreError::MissingFrames {
                segment: seg_path(&segments, seg),
                detail: format!(
                    "{} does not end at a batch marker, but {} exists",
                    seg_path(&segments, seg).display(),
                    seg_path(&segments, seg + 1).display()
                ),
            });
        }
        let unclean = std::fs::symlink_metadata(dir.join(INDEX_OPEN_SENTINEL)).is_ok();
        // the private index's directory: owned by every reader; a failed open removes it
        let private = tempfile::Builder::new()
            .prefix(".rdy-read-only-")
            .tempdir()?;
        // the writable open's floor, read from a private copy of the source index: damage
        // before it is acknowledged data, refused as the writable open refuses it
        let floor = read_only_floor(dir, unclean, private.path())?;
        let spans = Arc::new(RwLock::new(crate::dedup::SpanMap::load(
            dir,
            crate::dedup::MapOpen::ReadOnly,
        )?));
        let (log, tail) =
            SegmentLog::open_read_only(&segments, SEGMENT_MAX, dir, floor, Arc::clone(&spans))?;
        let tail = {
            let map = spans.read().unwrap_or_else(|e| e.into_inner());
            map.check_sealed(log.end())?;
            tail || map.torn()
        };
        let creation = read_creation(&log)?;
        let index = Index::open(&private.path().join("index.redb"))?;
        replay_into(&log, &index, ORIGIN, None, RefRules::new(creation))?;
        let shared = Arc::new(ReaderShared {
            dir: dir.to_path_buf(),
            segments: SegmentReader::open_with(&segments, Arc::clone(&spans)),
            sets: Mutex::new(IncludedSets::default()),
            frames_read: AtomicU64::new(0),
            refs_read: AtomicU64::new(0),
            kind_walks: AtomicU64::new(0),
            carried_frames_read: AtomicU64::new(0),
            maps: crate::snapshot::MapCache::new(),
            fold_held: AtomicBool::new(false),
            epoch: Arc::new(AtomicU64::new(0)),
            poisoned: AtomicBool::new(false),
            pending: AtomicBool::new(false),
            access,
            _hold: Some(ReadOnlyHold {
                _lock: lock.clone(),
                dir: private,
            }),
        });
        let reader = StoreReader {
            index: Arc::new(index),
            log: LogView::live(&shared),
            shared,
            tracking: Arc::default(),
            epoch: 0,
            preview: None,
            full_history: false,
        };
        let end = log.end();
        let mut store = Store {
            dir: dir.to_path_buf(),
            log,
            reader: Some(reader),
            _lock: lock,
            faults: Faults::default(),
            poisoned: false,
            synced: vec![],
            report: OpenReport {
                // an ignored tail is the leftover of a writer that died in a batch
                unclean_shutdown: unclean || tail,
                ..OpenReport::default()
            },
            opened: false,
            pending: 0,
            last_write: Instant::now(),
            checkpoint_frames: CHECKPOINT_FRAMES,
            checkpoints: 0,
            checkpoint_error: None,
            writes: 0,
            last_batch: vec![],
            last_batch_end: ORIGIN,
            held: false,
            no_map_pass: false,
            segment_max: SEGMENT_MAX,
            open: None,
            stale_index: false,
            creation,
            features: format::legacy_baseline_features(),
            held_features: None,
            accept_pending: false,
            completion_pending: false,
            synced_unindexed: false,
            last_rollback: None,
            bound: Bound::of(dir),
            lost: AtomicBool::new(false),
            _root: None,
        };
        // the log's features are the store's; FORMAT is judged as the writable open judges it,
        // and never repaired
        let Some(f) = store.features_ref()? else {
            return Err(format::other_build(dir, "has a log with no store features"));
        };
        format::check_features(&f)?;
        match format::read_format_file(dir)? {
            Some(mirror) if mirror == f || f.is_subset_of(&mirror) => {}
            // a newer rdy sealed an upgrade and did not finish it (its store check may have
            // failed): this rdy cannot run that rdy's completion, so it serves no read of it,
            // under either policy
            Some(mirror) if store.receipt_explains(&mirror, &f)? => {
                return Err(unfinished_upgrade(&f));
            }
            _ => return Err(format::unmirrored(dir)),
        }
        store.features = f;
        store.check_mode_against(store.creation)?;
        store.refuse_unfinished_removal()?;
        debug_assert_eq!(store.index().indexed_upto()?, end);
        store.opened = true;
        Ok(store)
    }

    /// `RedactionPending` when an authorized removal of this read-only store's log has not
    /// finished (a payload it authorizes is not all zero yet): no read handle escapes before a
    /// writable open finishes it. A span only a carried record explains that is not all zero is
    /// `RedactionCorrupt`, as the writable open finds it.
    fn refuse_unfinished_removal(&self) -> Result<(), StoreError> {
        let auth = Arc::clone(self.log.authorization());
        for (loc, hole) in &auth.holes {
            if self.log.hole_state(*loc, hole)? == Some(true) {
                continue;
            }
            if !auth.erasable(loc) {
                return Err(StoreError::corrupt_at(*loc));
            }
            return Err(StoreError::RedactionPending);
        }
        Ok(())
    }

    /// What this store's open permits: `ReadOnly` for a store with an unknown read-only
    /// feature (D-WWAK7). Its readers keep it ([`StoreReader::access`]).
    pub fn access(&self) -> format::StoreAccess {
        StoreReader::access(self)
    }

    /// The one gate of every write (append, ref, seal, take, removal, reindex): a read-only
    /// store refuses with `ReadOnly` (E_STORE_READ_ONLY), a store whose upgrade completion is
    /// pending with `UpgradeRequired`, and a writer whose project's `.rdy` or store is not the one
    /// it opened with an I/O error (the writer guard, D-BHHAH). It runs before a feature is
    /// activated, a held batch changes or a file is created.
    pub fn ensure_writable(&self) -> Result<(), StoreError> {
        StoreReader::ensure_writable(self)?;
        if self.completion_pending {
            return Err(StoreError::UpgradeRequired);
        }
        // D-BHHAH: a writer whose project's `.rdy` or store is not the one it opened refuses at
        // the head of every write, before anything reads or opens a file by the store's path
        self.check_bound()
    }

    /// Whether a sealed upgrade of this store waits for its completion: the engine's full
    /// fsck, then `crate::upgrade::publish_checked`. Writes are refused until then.
    pub fn upgrade_pending(&self) -> bool {
        self.completion_pending
    }

    /// Reads `FORMAT` again after the upgrade's completion published it: the completion is no
    /// longer pending once the mirror lists the log's features. Returns whether it still is.
    pub fn refresh_upgrade_pending(&mut self) -> Result<bool, StoreError> {
        if self.completion_pending {
            let mirror = format::read_format_file(&self.dir)?;
            self.completion_pending = !mirror.is_some_and(|m| self.features.is_subset_of(&m));
        }
        Ok(self.completion_pending)
    }

    /// The log's `meta/store_features` ref, as the index holds it; an invalid manifest is the
    /// manifest refusal.
    fn features_ref(&self) -> Result<Option<StoreFeatures>, StoreError> {
        self.index()
            .get_ref(format::REF_STORE_FEATURES)?
            .map(|v| format::decode_features(&v))
            .transpose()
    }

    /// The log's historical `meta/store_format` ref, as the index holds it.
    fn scalar_ref(&self) -> Result<Option<u32>, StoreError> {
        self.index()
            .get_ref(format::REF_STORE_FORMAT)?
            .map(|v| {
                format::decode_u32(&v).ok_or_else(|| {
                    StoreError::Decode(format!(
                        "the log's ref {} is not a decimal number",
                        format::REF_STORE_FORMAT
                    ))
                })
            })
            .transpose()
    }

    /// Refuses log features `f` that this rdy may not write, and features `FORMAT` does not
    /// list (`FORMAT` may list more: a first use whose batch did not seal). Then they are the
    /// store's. With `repair` (`f` is the caught-up log's), a `FORMAT` that lists more is put
    /// back to `f`: the sealed log is the authority.
    fn check_log_features(&mut self, f: &StoreFeatures, repair: bool) -> Result<(), StoreError> {
        if let Err(refusal) = format::check_writable(f) {
            // a sealed upgrade to a read-only feature this rdy does not know, which a newer rdy
            // did not finish: this rdy cannot complete it (ruling task-9), whatever FORMAT says
            if matches!(format::check_features(f), Ok(format::StoreAccess::ReadOnly))
                && let Some(mirror) = format::read_format_file(&self.dir)?
                && mirror != *f
                && !f.is_subset_of(&mirror)
                && self.receipt_explains(&mirror, f)?
            {
                return Err(unfinished_upgrade(f));
            }
            return Err(refusal);
        }
        match format::read_format_file(&self.dir)? {
            Some(mirror) if mirror == *f => {}
            Some(mirror) if f.is_subset_of(&mirror) => {
                if repair {
                    format::write_format_file(&self.dir, f)?;
                }
            }
            // a follower's log is ahead of its mirror after an interrupted follow: the source's
            // sealed refs are the truth, with no local batch
            Some(mirror)
                if matches!(self.shared.access, Access::Follower { .. })
                    && mirror.is_subset_of(f) =>
            {
                if repair {
                    format::write_format_file(&self.dir, f)?;
                }
            }
            Some(mirror) if self.receipt_explains(&mirror, f)? => {
                // a sealed upgrade the engine has not completed: only an open that completes
                // it (or the upgrade's own) accepts it, and it refuses writes until then
                if !self.accept_pending {
                    return Err(StoreError::UpgradeRequired);
                }
                self.completion_pending = true;
            }
            _ => return Err(format::unmirrored(&self.dir)),
        }
        self.features = f.clone();
        Ok(())
    }

    /// Whether the log's last upgrade receipt (`meta/upgrade`, as the index holds it) took the
    /// store from `mirror` to `log`: a `FORMAT` the upgrade has not published yet.
    fn receipt_explains(
        &self,
        mirror: &StoreFeatures,
        log: &StoreFeatures,
    ) -> Result<bool, StoreError> {
        let Some(v) = self.index().get_ref(format::REF_UPGRADE)? else {
            return Ok(false);
        };
        Ok(format::UpgradeReceipt::parse(&v)
            .is_ok_and(|r| r.from == mirror.hash() && r.to == log.hash()))
    }

    /// Makes the log hold the store's features, which `FORMAT` (already checked) mirrors. The
    /// log's ref is the truth. A log with frames and no features ref is refused: an index with
    /// no ref over a log with frames may have lost it (an old partial rebuild), so the index is
    /// first rebuilt from the log and asked again; a log that holds only a scalar store format is
    /// refused by that number. A new store (an empty log; `create` wrote `FORMAT` first) gets the
    /// ref and its repo id (`meta/repo_id`) as one marked batch, then a checkpoint. A crash
    /// before that leaves `FORMAT` and an empty log, which the next open finishes.
    /// (`create_holder` writes `FORMAT` only after this.)
    ///
    /// With `holder`, the new store's batch is the one it names: the features, its repo id, a
    /// holder's `meta/store_mode`, then each origin it names, in its order.
    fn ensure_format(&mut self, holder: Option<NewStore<'_>>) -> Result<(), StoreError> {
        let held_frames = self.log.end()
            != Location {
                segment: 0,
                offset: 0,
            };
        match self.features_ref()? {
            Some(f) => self.check_log_features(&f, true)?,
            None if held_frames => {
                // an index that lost the ref (an old partial rebuild) is rebuilt from the log;
                // a log that really has no features ref is still refused
                self.reindex_with(false)?;
                self.report.index_rebuilt = true;
                match self.features_ref()? {
                    Some(f) => self.check_log_features(&f, true)?,
                    None => {
                        return Err(match self.scalar_ref()? {
                            Some(n) => format::scalar_refusal(&self.dir, n),
                            None => {
                                format::other_build(&self.dir, "has a log with no store features")
                            }
                        });
                    }
                }
            }
            None => {
                // the features FORMAT mirrors (a new store's baseline), or the new-store
                // baseline for a holder, whose FORMAT comes after this batch; a store with no
                // FORMAT predates snapshot deltas
                let features = match holder {
                    Some(n) if n.mode == StoreMode::Holder => format::creation_baseline(),
                    _ => format::read_format_file(&self.dir)?
                        .unwrap_or_else(format::legacy_baseline_features),
                };
                // one batch of the features and the repo id (D-DAGNB): set_refs refuses meta/
                // refs
                let mut refs = vec![
                    (format::REF_STORE_FEATURES.into(), features.to_json()),
                    (
                        crate::meta::REF_REPO_ID.into(),
                        crate::meta::encode_repo_id(
                            &holder.map_or_else(RepoId::new, |h| h.repo_id),
                        ),
                    ),
                ];
                if let Some(h) = holder {
                    // a holder's mode is the creation's (D-BPYN8): this batch is the only place
                    if h.mode == StoreMode::Holder {
                        refs.push((
                            crate::holder::REF_STORE_MODE.into(),
                            crate::holder::HOLDER_MODE.to_vec(),
                        ));
                    }
                    // its counted fork origins (D-HX6BX): in the order given, after the mode
                    for o in h.origins {
                        refs.push((
                            crate::meta::REF_ORIGIN.into(),
                            crate::meta::encode_origin(o),
                        ));
                    }
                }
                let items = self.ref_items(refs);
                self.write_refs(items, RefWrite::Unchecked)?;
                self.creation = Creation {
                    mode: holder.map_or(StoreMode::Project, |h| h.mode),
                    end: self.log.end(),
                };
                // a store that maps spans has its empty span map from creation (D-1ER84)
                if features.has(format::FEATURE_DEDUP_SPANS) {
                    match crate::dedup::SpanMap::create(&self.dir) {
                        Ok(()) => {}
                        Err(StoreError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        }
                        Err(e) => return Err(e),
                    }
                }
                self.features = features;
                // a new store is durable from its first open
                self.checkpoint()?;
            }
        }
        Ok(())
    }

    /// The features the log's latest `meta/store_features` ref holds.
    pub fn features(&self) -> &StoreFeatures {
        &self.features
    }

    /// Whether feature `name` is active for every frame the log holds now: the sealed features,
    /// or the open held batch's when one of its writes activated one (they only add). A record
    /// that needs a feature (`format::required_features`) is in the log only when it is.
    pub fn has_feature_now(&self, name: &str) -> bool {
        self.held_features
            .as_ref()
            .unwrap_or(&self.features)
            .has(name)
    }

    /// Test hook: [`Store::commit_upgrade`], with its checks, of the step objects `objects`
    /// (as a registered step would hand them over) and the two refs.
    #[doc(hidden)]
    pub fn commit_upgrade_for_tests(
        &mut self,
        features: &StoreFeatures,
        receipt: &[u8],
        objects: Vec<(u8, Vec<u8>)>,
    ) -> Result<Hash, StoreError> {
        self.commit_upgrade(features, receipt, objects)
    }

    /// [`Store::commit_upgrade`] of a batch with no step objects.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn commit_upgrade_refs(
        &mut self,
        features: &StoreFeatures,
        receipt: &[u8],
    ) -> Result<Hash, StoreError> {
        self.commit_upgrade(features, receipt, vec![])
    }

    /// The upgrade transaction's commit (D-WWAK7): the registered steps' objects (`objects`),
    /// then exactly the features ref (`features`) and the receipt ref (`receipt`, an
    /// [`format::UpgradeReceipt`]'s JSON), in one unheld batch. Refused with a held batch open,
    /// a receipt that does not validate, a receipt whose `source_end` is not the current sealed
    /// end, whose `from` is not the current manifest's hash, or whose `to` is not `features`'
    /// hash; and objects the receipt's steps do not produce
    /// (`crate::snapshot_upgrade::check_batch`: the snapshot-delta step's deltas, each held
    /// landing's one, and nothing else). `features` must name every feature the objects use:
    /// the batch activates no feature of its own. Returns the batch's `BATCH_COMMIT` hash. No
    /// public ref write passes these checks.
    ///
    /// The marker's sync is the commit point. A failure before it rolls the batch back, as a
    /// failed write does. A failure after it (the index update) keeps the batch: the store's
    /// features become the batch's, the index is rebuilt from the log, and the error is
    /// returned, so the receipt waits for the upgrade's completion.
    pub(crate) fn commit_upgrade(
        &mut self,
        features: &StoreFeatures,
        receipt: &[u8],
        objects: Vec<(u8, Vec<u8>)>,
    ) -> Result<Hash, StoreError> {
        if self.open.is_some() {
            return Err(batch_open("before the upgrade batch"));
        }
        let r = format::UpgradeReceipt::parse(receipt).map_err(StoreError::Refused)?;
        if r.source_end != self.log.end() {
            return Err(StoreError::Refused(
                "the upgrade receipt does not start at the sealed end".into(),
            ));
        }
        if r.from != self.features.hash() {
            return Err(StoreError::Refused(
                "the upgrade receipt does not start from the store's features".into(),
            ));
        }
        if r.to != features.hash() {
            return Err(StoreError::Refused(
                "the upgrade receipt does not end at the new features".into(),
            ));
        }
        features.validate().map_err(|e| e.store_error())?;
        crate::snapshot_upgrade::check_batch(self, &r.steps, &objects)?;
        // the batch activates no feature of its own: every feature a step object uses is one
        // the batch's features name
        let unnamed = objects.iter().any(|(raw, payload)| {
            format::required_features(*raw, payload)
                .iter()
                .any(|f| !features.has(&f.name))
        });
        if unnamed {
            return Err(StoreError::Refused(
                crate::snapshot_upgrade::UPGRADE_BATCH.into(),
            ));
        }
        let mut items = objects;
        items.extend(self.ref_items(vec![
            (format::REF_STORE_FEATURES.into(), features.to_json()),
            (format::REF_UPGRADE.into(), receipt.to_vec()),
        ]));
        // where the batch starts: the end, or the next segment's start when it rolls
        let start = self.log.batch_start(&items);
        let held = self.held;
        self.held = false;
        self.synced_unindexed = false;
        let wrote = self.write_refs(items, RefWrite::Upgrade);
        self.held = held;
        if let Err(e) = wrote {
            if std::mem::take(&mut self.synced_unindexed) {
                // past the commit point: the batch is durable, and the features are the log's.
                // The index is rebuilt from the log; if that fails too, the handle is poisoned
                // and its close removes the index, which the next open rebuilds
                self.features = features.clone();
                if self.reindex().is_err() {
                    self.poison();
                }
            }
            return Err(e);
        }
        self.features = features.clone();
        // the batch's marker, as the log wrote it: the last frame from the batch's start
        self.log
            .scan_from(start)?
            .last()
            .filter(|(_, kind, _)| *kind == kinds::BATCH_COMMIT)
            .map(|(_, _, hash)| *hash)
            .ok_or_else(|| StoreError::Decode("the upgrade batch has no marker".into()))
    }

    /// Test hook: the directories `open` fsynced because it created something in them.
    #[doc(hidden)]
    pub fn durable_dirs(&self) -> &[PathBuf] {
        &self.synced
    }

    /// What the open that produced this store did.
    pub fn open_report(&self) -> &OpenReport {
        &self.report
    }

    /// A reader of this store: a clone of its own (rdr1), which captures the family's redaction
    /// epoch now.
    pub fn reader(&self) -> StoreReader {
        let mut r = StoreReader::clone(self);
        r.epoch = r.shared.epoch.load(Ordering::Acquire);
        r.preview = None;
        r.full_history = false;
        r
    }

    /// A reader of this store that reads through `preview`'s masks too.
    pub(crate) fn reader_with_preview(
        &self,
        preview: Arc<crate::redaction::Preview>,
    ) -> StoreReader {
        let mut r = self.reader();
        r.preview = Some(preview);
        r
    }

    /// Poisons the store: every later write fails until reopen, and its readers' epoch checks
    /// fail.
    fn poison(&mut self) {
        self.poisoned = true;
        if let Some(r) = &self.reader {
            r.shared.poisoned.store(true, Ordering::Release);
        }
    }

    /// The logical kind and hash of every data frame the last successful `write` appended, after
    /// dedupe and in write order (batch markers excluded); empty right after open and after a write
    /// that appended nothing. A failed write leaves it as it was. With held batches, the last
    /// sealed batch: a held write sets it only when it appended nothing and no batch is open.
    pub fn last_batch(&self) -> &[(u8, Hash)] {
        &self.last_batch
    }

    /// The end of the log right after the last successful `write` (with held batches, the last
    /// seal); the origin right after open.
    pub fn last_batch_end(&self) -> Location {
        self.last_batch_end
    }

    /// The end of the last sealed batch (the open held batch's start, else the end of the log)
    /// and the hash of that batch's last frame, its batch marker (D-77GYQ: the record outside
    /// the store that lets the first batch after open trust the open-move tables). It reads at
    /// most 64 frame headers just before that end (a marker's payload is at most 64 bytes) and
    /// one marker frame; it never walks the log. `None` when no marker that matches its batch's
    /// start ends there: an empty log, or a segment that starts there.
    pub fn last_sealed_frame(&self) -> Result<Option<(Location, Hash)>, StoreError> {
        let end = self.open.as_ref().map_or(self.log.end(), |o| o.start);
        let Some(f) = self.log.readers().get(end.segment as usize) else {
            return Ok(None);
        };
        for len in 1..=crate::segment::MARKER_MAX {
            let Some(at) = end.offset.checked_sub(HEADER + len) else {
                break;
            };
            // the header and its payload must end exactly at `end`
            let Some((n, kind, _)) = crate::segment::header_at(f, at, end.offset)? else {
                continue;
            };
            if u64::from(n) != len || kind != kinds::BATCH_COMMIT {
                continue;
            }
            let loc = Location {
                segment: end.segment,
                offset: at,
            };
            let (_, hash, payload) = self.log.read_hashed(loc)?;
            let Some(m) = kinds::BatchCommit::decode(&payload) else {
                continue;
            };
            if m.start.segment == end.segment && m.start.offset <= at {
                return Ok(Some((end, hash)));
            }
        }
        Ok(None)
    }

    /// Turns held batches on or off (plan M2e2, D-Z0EMP). Turning them off seals an open batch
    /// first.
    pub fn set_held(&mut self, on: bool) -> Result<(), StoreError> {
        if !on && self.open.is_some() {
            self.seal(vec![])?;
        }
        self.held = on;
        Ok(())
    }

    /// Whether held batches are on.
    pub(crate) fn held(&self) -> bool {
        self.held
    }

    /// Runs `f` with threshold span-mapping passes off on this handle (a receiving operation),
    /// then, for the outermost call, leaves what the log now holds unmapped to the next compact
    /// (`Store::leave_received`): no later ordinary write maps it.
    pub(crate) fn without_map_pass<T>(&mut self, f: impl FnOnce(&mut Store) -> T) -> T {
        let was = std::mem::replace(&mut self.no_map_pass, true);
        let out = f(self);
        self.no_map_pass = was;
        if !was {
            self.leave_received();
        }
        out
    }

    /// The log itself, for the byte report of `crate::compact`.
    pub(crate) fn segment_log(&self) -> &SegmentLog {
        &self.log
    }

    /// The kind and hash of each frame of the open held batch, in order; `None` when no batch is
    /// open.
    /// (Each frame by its logical kind, `crate::codec`.)
    pub fn open_batch(&self) -> Option<&[(u8, Hash)]> {
        self.open.as_ref().map(|o| &o.frames[..])
    }

    /// Ends the held batch: appends `last` (the batch's TRANSITION frame, or nothing) to it,
    /// writes the marker over every frame of the batch and syncs once, then indexes `last`. One
    /// sync per batch, held or not. With no batch open and `last` empty it does nothing; with no
    /// batch open and `last` not empty it opens one first (a reload batch holds only its record).
    ///
    /// Like `write`, it refuses a redaction record (kinds 20 to 23) and an item that would bring
    /// back a removed hash, before anything is appended. If the batch holds a redaction apply,
    /// `last` must be empty or one TRANSITION frame (`Refused` otherwise, the batch still open).
    ///
    /// A failure truncates the log to the batch's start. If a batch was open, it also poisons the
    /// store: the index already holds entries of frames that are gone, so every later write and
    /// every checkpoint fails until reopen. If no batch was open, the index holds nothing of the
    /// batch, so the store keeps working, as after a failed write. The error is returned.
    pub fn seal(&mut self, last: Vec<(u8, Vec<u8>)>) -> Result<(), StoreError> {
        self.refuse_follower_write()?;
        let was_open = self.open.is_some();
        if !was_open && last.is_empty() {
            return Ok(());
        }
        self.ensure_writable()?;
        if self.poisoned {
            return Err(self.poisoned_err());
        }
        // the same refusals as `write`, before anything is appended: a redaction record (only
        // the store's checked redaction writers write one) or an item that would bring back a
        // removed hash is refused with the batch still open, and nothing poisoned
        crate::redaction::refuse_redaction_kinds(&last)?;
        crate::plan::refuse_plan_writes(&last)?;
        self.check_refs(&last, RefWrite::Public)?;
        self.refuse_removed(&last)?;
        self.check_new_signatures(&last)?;
        // a held batch that holds a redaction apply seals through the apply hook, which never
        // takes the rollback below once the batch is synced
        if self.open.as_ref().is_some_and(|o| {
            o.frames
                .iter()
                .any(|(k, _)| crate::codec::logical_kind(*k) == kinds::REDACTION_APPLY)
        }) {
            // the batch's features become the store's at its sync (`seal_held_apply`); a refusal
            // keeps the batch open with them, and only a confirmed rollback puts FORMAT back
            return self.seal_held_apply(last).map(|_| ());
        }
        // `last` is decoded before anything is appended: a value that does not decode is
        // refused with the batch still open, and nothing poisoned
        let mut probe = Resolver::new(&NoneHeld);
        for (kind, payload) in &last {
            entries_for_frame(*kind, Hash::of(payload), ORIGIN, payload, &mut probe)?;
        }
        let (last, activated, published) = self.first_use(last, RefWrite::Public)?;
        let start = self.open.as_ref().map_or(self.log.end(), |o| o.start);
        match self.seal_batch(last) {
            Ok(()) => {
                if let Some(f) = activated.or_else(|| self.held_features.take()) {
                    self.features = f;
                }
                self.held_features = None;
                // D-1ER84: a sealed ordinary write past the unmapped-byte threshold maps once
                // its batch is durable; the pass never changes this seal's reply
                if !self.no_map_pass {
                    self.threshold_pass();
                }
                Ok(())
            }
            Err(e) => {
                let ahead = published || self.held_features.is_some();
                self.held_features = None;
                self.open = None;
                if was_open {
                    self.poison();
                    self.stale_index = true;
                }
                // as in `write`: a log that cannot be rolled back poisons the store, and keeps
                // the FORMAT it published (its marked batch may still be in the log; the next
                // open judges by the log)
                if self.roll_back(start) && ahead {
                    self.restore_mirror();
                }
                Err(e)
            }
        }
    }

    /// [`Store::seal`], reporting what became of the batch when it fails (plan M4bc): refused
    /// before anything was appended (the batch is still open), cut back to its start (a
    /// confirmed rollback), or neither proved (an unproven rollback, or a redaction apply whose
    /// failure came after its sync). The store poisons and restores `FORMAT` exactly as `seal`
    /// does.
    pub fn seal_reporting(&mut self, last: Vec<(u8, Vec<u8>)>) -> Result<(), SealFailure> {
        let was_open = self.open.is_some();
        self.last_rollback = None;
        self.seal(last).map_err(|error| {
            let rollback = match self.last_rollback.take() {
                Some(true) => Some(Rollback::Confirmed),
                Some(false) => Some(Rollback::Unproven),
                // nothing was cut: a refusal before any append leaves the batch as it was
                None if self.open.is_some() || !was_open => None,
                // a batch that is gone with no cut stays in the log
                None => Some(Rollback::Unproven),
            };
            SealFailure { error, rollback }
        })
    }

    /// `seal` once `last` decoded: its frames are indexed at their places once appended.
    fn seal_batch(&mut self, last: Vec<(u8, Vec<u8>)>) -> Result<(), StoreError> {
        let placed = self.log.append_frames(&last, self.open.is_none())?;
        if let Some((loc, _)) = placed.first() {
            self.open.get_or_insert(OpenBatch {
                start: *loc,
                frames: vec![],
            });
        }
        let open = self.open.as_mut().expect("a batch is open");
        open.frames.extend(
            last.iter()
                .zip(&placed)
                .map(|((k, _), (_, h))| (crate::codec::logical_kind(*k), *h)),
        );
        let placed_entries = self.placed_entries(&last, &placed)?;
        self.refuse_twin_deltas(&placed_entries)?;
        self.log.crash_point(CrashPoint::BeforeMarker);
        let open = self.open.as_ref().expect("a batch is open");
        self.log
            .append_marker(open.start, open.frames.iter().map(|(_, h)| h))?;
        self.log.crash_point(CrashPoint::BeforeSync);
        self.log.sync()?;
        self.log.crash_point(CrashPoint::AfterSync);
        if self.take_index_fault() {
            return Err(StoreError::Db("injected index failure".into()));
        }
        self.index().apply(&placed_entries, self.log.end())?;
        self.log.crash_point(CrashPoint::AfterIndex);
        let open = self.open.take().expect("a batch is open");
        self.acknowledge(open.frames);
        Ok(())
    }

    /// [`Store::placed_entries`] for a batch that `auth` (its validated authorization) reads:
    /// a request's entry is the one `auth` gives it, and a foreign removal's proof record is an
    /// object only (`crate::foreign_removal`). A foreign removal whose request an earlier batch
    /// stored (an earlier take of another request of the same landing gave it no objects) gets
    /// that request's entry again from `auth`, before its apply, so the apply activates the
    /// versions it erases.
    fn placed_entries_under(
        &self,
        frames: &[(u8, Vec<u8>)],
        placed: &[(Location, Hash)],
        auth: &crate::redaction_io::Authorization,
    ) -> Result<Vec<IndexEntry>, StoreError> {
        let reader = self.reader();
        let mut r = Resolver::new(&reader);
        let mut redo = BatchRedo::default();
        let derive: crate::plan::Derive<'_> =
            &|r, f| frame_entries(f.kind, f.hash, f.loc, f.payload, r, f.checked);
        let mut out = vec![];
        for ((kind, payload), (at, hash)) in frames.iter().zip(placed) {
            if crate::codec::logical_kind(*kind) == kinds::REDACTION_APPLY
                && let Some(request) = auth.foreign.request_of_apply(*at)
                && !frames.iter().any(|(k, p)| {
                    crate::codec::logical_kind(*k) == kinds::REDACTION && Hash::of(p) == request
                })
            {
                let (raw, stored) = reader.get_kind_raw(kinds::REDACTION, &request)?;
                out.push(auth.request_entry(raw, request, &stored)?);
            }
            if let Some(e) = auth.foreign.frame_entries(*kind, *hash, *at) {
                r.note(crate::codec::logical_kind(*kind), *hash, *at)?;
                out.extend(e);
            } else if crate::codec::logical_kind(*kind) == kinds::REDACTION {
                r.note(kinds::REDACTION, *hash, *at)?;
                out.push(IndexEntry::Object {
                    kind: kinds::REDACTION,
                    hash: *hash,
                    loc: *at,
                });
                out.extend(links_entry(*kind, *hash, payload));
                out.push(auth.request_entry(*kind, *hash, payload)?);
            } else {
                let es = entries_for_frame(*kind, *hash, *at, payload, &mut r)?;
                redo.take(&r, es, &mut out, *kind, *hash, *at, payload, None)?;
            }
            let logical = crate::codec::logical_kind(*kind);
            redo.on_noted(&r, logical, hash, &mut out, derive)?;
        }
        redo.finish(&r, &mut out, derive)?;
        Ok(out)
    }

    /// The index entries of `frames`, appended at `placed`, in order: each read against the
    /// store and the frames before it.
    fn placed_entries(
        &self,
        frames: &[(u8, Vec<u8>)],
        placed: &[(Location, Hash)],
    ) -> Result<Vec<IndexEntry>, StoreError> {
        placed_entries_with(&self.reader(), frames, placed, None)
    }

    /// What a batch does once it is durable in the log: it becomes `last_batch`, and the index
    /// may checkpoint.
    fn acknowledge(&mut self, frames: Vec<(u8, Hash)>) {
        // The write is acknowledged: it is durable in the log. A checkpoint is only the index
        // catching up, so a failure of one is recorded and retried, never returned.
        self.pending += frames.len() as u64 + 1;
        // the batch's objects by their logical kinds (`crate::codec`)
        self.last_batch = frames
            .into_iter()
            .map(|(k, h)| (crate::codec::logical_kind(k), h))
            .collect();
        self.last_batch_end = self.log.end();
        self.last_write = Instant::now();
        if self.pending >= self.checkpoint_frames
            && let Err(e) = self.checkpoint()
        {
            self.checkpoint_error = Some(e.to_string());
        }
    }

    /// Whether the injected index fault fires for this batch (`fail_next_index_apply`,
    /// `fail_index_apply_after`).
    fn take_index_fault(&mut self) -> bool {
        let after = match self.faults.index_apply_after {
            Some(0) => self.faults.index_apply_after.take().is_some(),
            Some(n) => {
                self.faults.index_apply_after = Some(n - 1);
                false
            }
            None => false,
        };
        std::mem::take(&mut self.faults.index_apply) || after
    }

    /// Drops the store's own reader, and with it the store's `Arc` of the index, keeping what
    /// readers share. The database closes now unless a cloned reader still holds it.
    fn drop_index(&mut self) -> Option<(Arc<ReaderShared>, Arc<Tracking>)> {
        self.reader.take().map(
            |StoreReader {
                 index,
                 shared,
                 tracking,
                 ..
             }| {
                drop(index);
                (shared, tracking)
            },
        )
    }

    /// Makes `index` the store's index, in a new reader that shares everything else with the old.
    fn set_index(&mut self, (shared, tracking): (Arc<ReaderShared>, Arc<Tracking>), index: Index) {
        let epoch = shared.epoch.load(Ordering::Acquire);
        // maps read through the old index are not this index's
        shared.maps.clear();
        self.reader = Some(StoreReader {
            index: Arc::new(index),
            log: LogView::live(&shared),
            shared,
            tracking,
            epoch,
            preview: None,
            full_history: false,
        });
    }

    /// trk1: the tracking fields the freeze checks of later commits and landings let change on
    /// an accepted or rejected decision (the engine passes its pack's). Readers taken before
    /// keep the fields they were taken with.
    pub fn set_tracking(&mut self, t: Tracking) {
        self.reader
            .as_mut()
            .expect("the store is open until close")
            .tracking = Arc::new(t);
    }

    /// Replays the frames past the index's `indexed_upto` into it, streaming the log and applying
    /// its entries every `CATCH_UP_CHUNK` frames, so it never holds more than one chunk. Ends with
    /// a checkpoint.
    ///
    /// If `indexed_upto` is not a frame start in this log, the index is not trustworthy: it is set
    /// aside and the whole log is replayed into an empty one. Any other failure is returned with
    /// the index in place.
    ///
    /// The ref rules (`crate::holder`) judge the log, not the index: a holder's catch-up first
    /// walks the log up to `indexed_upto`, even with nothing left to replay, then replays with
    /// those rules. A project's rules hold no state across frames (a mode ref is refused outside
    /// the first batch, which sets none), and any mode ref the index holds fails the open's
    /// `check_mode_against`, so a project's catch-up skips that walk.
    fn catch_up(&mut self) -> Result<CatchUp, StoreError> {
        let from = self.index().indexed_upto()?;
        let end = self.log.end();
        if from < end && self.index_point_unusable(from, end)? {
            // close the file before it is renamed
            let shared = self.drop_index().expect("the store is open until close");
            let path = self.dir.join("index.redb");
            set_aside(&path)?;
            self.set_index(shared, Index::open(&path)?);
            self.report.index_rebuilt = true;
            return self.replay_from(ORIGIN, RefRules::new(self.creation));
        }
        let rules = match self.creation.mode {
            StoreMode::Project => RefRules::new(self.creation),
            StoreMode::Holder => RefRules::of_log(
                self.segments(),
                &self.log.authorization().holes,
                self.creation,
                from.min(end),
            )?,
        };
        if from >= end {
            return Ok(CatchUp::default());
        }
        self.replay_from(from, rules)
    }

    /// True if the frame at `from` (before the end of the log and of its segment) cannot be read:
    /// `from` is then no frame start, and the index that holds it is what is wrong.
    ///
    /// A `from` past the end of its segment is not that: the index acknowledged frames the log no
    /// longer holds, so it is `MissingFrames` (seg1), and the index stays as it is.
    fn index_point_unusable(&self, from: Location, end: Location) -> Result<bool, StoreError> {
        if (from.segment == 0 && from.offset == 0) || from >= end {
            return Ok(false);
        }
        let len = self.log.segment_len(from.segment)?;
        if from.offset > len {
            return Err(StoreError::MissingFrames {
                segment: seg_path(&self.dir.join("segments"), from.segment),
                detail: format!(
                    "the index acknowledges writes up to segment {} offset {}, but that segment ends at offset {len}",
                    from.segment, from.offset
                ),
            });
        }
        // at the end of its segment, the next one follows
        Ok(from.offset < len && !self.log.frame_readable(from)?)
    }

    fn replay_from(&mut self, from: Location, rules: RefRules) -> Result<CatchUp, StoreError> {
        let fail_after = self.faults.replay_after.take();
        let done = replay_into(&self.log, self.index(), from, fail_after, rules)?;
        if from == ORIGIN {
            // an empty index built from the log's start holds nothing a removal erased
            self.index().clear_erase_due(false)?;
        }
        // the replayed frames are in the log, not yet in the durable index
        self.checkpoint_index()?;
        Ok(done)
    }

    /// Reads and hash-checks every frame in every segment and checks every batch marker;
    /// returns the number of data frames (markers are not counted).
    pub fn verify(&self) -> Result<usize, StoreError> {
        if self.open.is_some() {
            return Err(batch_open("first"));
        }
        Ok(self.log.verify_frames()?)
    }

    /// Every table of the index as raw rows (fsck2: a reindex must reproduce them).
    #[doc(hidden)]
    pub fn index_dump_for_tests(&self) -> Result<crate::index::IndexDump, StoreError> {
        self.index().dump()
    }

    /// Writes one raw `producers` row (a test hook that damages the index).
    #[doc(hidden)]
    pub fn put_raw_producer_for_tests(&mut self, key: &[u8]) -> Result<(), StoreError> {
        self.index().put_raw_producer_for_tests(key)
    }

    /// Makes `ix`, built in `tmp`, the store's index at `path`, and erases the index it replaces
    /// (D-6H0ZX). The old file first gets a second name, `index.redb.erase`, and the directory is
    /// synced (`Index::erase_on_close`). Then the store's reader takes `ix`. When no other reader
    /// holds the old index, it is closed and its file overwritten with zeros and synced, and the
    /// second name goes; only then is `tmp` renamed over `path`. A reader cloned before still
    /// holds the old index: the rename comes first, and the file is zeroed through the kept
    /// handle when the last holder drops it, while the second name keeps it reachable, so a
    /// kill in between leaves the name and the next open zeroes the file. A kill after the zeros
    /// and before the rename leaves a zeroed `index.redb`, which the next open reads as damage and
    /// rebuilds from the log. An old file with more than one link is not zeroed (it is logged).
    fn publish_erasing(&mut self, path: &Path, tmp: &Path, ix: Index) -> Result<(), StoreError> {
        let old = Arc::clone(&self.index);
        if let Err(e) = old.erase_on_close(path) {
            drop(ix);
            let _ = remove_if_present(tmp);
            return Err(e);
        }
        let keep = (Arc::clone(&self.shared), Arc::clone(&self.tracking));
        self.set_index(keep, ix);
        // the store's reader held the only other handle: the old index closes and is zeroed now
        let erased = match Arc::try_unwrap(old) {
            Ok(old) => old.close_and_erase(),
            Err(_) => Ok(()),
        };
        // the new index takes the name even when the zeros failed, so the old file is gone; the
        // rename is not `pio::rename_durable` for the reason `reindex_with` gives. On Windows a
        // scanner can map the zeroed file and refuse its replacement: the old name is then
        // removed first (a kill in between leaves no index, and the next open rebuilds it)
        let renamed = fsutil::rename_over_held(tmp, path);
        erased?;
        renamed?;
        crate::redaction_io::hit(crate::redaction_io::Failpoint::AfterIndexPublish)?;
        Ok(())
    }

    /// Rebuilds the index from the log. The new index is built in `index.redb.tmp` and is renamed
    /// over `index.redb` only when it is complete and durable. A failure leaves the old index in
    /// place as the store's index, and removes the temp file. The store's reader then holds the
    /// new index; a reader cloned before keeps the old one, which stays readable through its open
    /// file until that reader drops (Unix). A temp that a kill leaves behind is removed by the
    /// next open, which holds the lock.
    pub fn reindex(&mut self) -> Result<(), StoreError> {
        self.ensure_writable()?;
        self.reindex_with(false)
    }

    /// A removal's [`Store::reindex`] (D-6H0ZX): the replaced index file is overwritten with
    /// zeros and synced before the new index takes its name, so no text the old index held (a
    /// cached drawing) survives in free disk space. When a reader cloned before still holds the
    /// old index, the file is zeroed when that reader drops it.
    fn reindex_after_removal(&mut self) -> Result<(), StoreError> {
        self.reindex_with(true)
    }

    fn reindex_with(&mut self, erase_old: bool) -> Result<(), StoreError> {
        if self.open.is_some() {
            return Err(batch_open("first"));
        }
        // an index that applied a removal since it was built may hold what the removal erased
        let erase_old = erase_old_due(erase_old, self.index().erase_due());
        let path = self.dir.join("index.redb");
        let tmp = self.dir.join(INDEX_TMP);
        // a leftover temp is an older failed rebuild; `Index::open` would reuse it
        remove_if_present(&tmp)?;
        let fail_after = self.faults.replay_after.take();
        // an error at any step, the open of the temp included, removes the temp
        let built = Index::open(&tmp).and_then(|ix| {
            replay_into(
                &self.log,
                &ix,
                ORIGIN,
                fail_after,
                RefRules::new(self.creation),
            )?;
            // built from the log's start: it holds nothing a removal erased, and no drawing
            ix.clear_erase_due(true)?;
            // durable before it becomes the index
            ix.checkpoint()?;
            crate::redaction_io::hit(crate::redaction_io::Failpoint::BeforeIndexPublish)?;
            Ok(ix)
        });
        let ix = match built {
            Ok(ix) => ix,
            Err(e) => {
                let _ = remove_if_present(&tmp);
                return Err(e);
            }
        };
        if erase_old {
            self.publish_erasing(&path, &tmp, ix)?;
        } else {
            // The old index is still open here (this store's reader, and maybe a reader cloned
            // before), and Windows' write-through `MoveFileExW` refuses to replace an open file
            // (ERROR_ACCESS_DENIED). So the new index takes the name with the platform rename
            // that replaces an open file, and the directory flush below makes it durable.
            if let Err(e) = std::fs::rename(&tmp, &path) {
                drop(ix);
                let _ = remove_if_present(&tmp);
                return Err(e.into());
            }
            // the handle opened on the temp path keeps working after the rename
            let keep = (Arc::clone(&self.shared), Arc::clone(&self.tracking));
            self.set_index(keep, ix);
        }
        self.shared
            .sets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending = 0;
        self.stale_index = false;
        fsutil::sync_dir(&self.dir)?;
        Ok(())
    }

    /// Writes `items` as one batch: one marker and one sync. With held batches on, the frames
    /// join the open batch instead (no marker, no sync; `seal` ends it), and are indexed at once;
    /// a held batch that holds a redaction apply takes no more writes until its seal.
    ///
    /// A redaction record (kinds 20 to 23) is refused: only the store's checked redaction writers
    /// write one. So is an item whose hash a redaction removed (`Redacted`, naming the request):
    /// a removed block, change or chunk never comes back, nor does a blob that shares a removed
    /// chunk, nor a change that embeds a removed block version. Nothing is written then.
    ///
    /// The mode ref is never written (`store mode cannot change`); in a holder, a ref outside its
    /// families, or an `answer/tag-object:` ref, is refused (`crate::holder`).
    pub fn write(&mut self, items: Vec<(u8, Vec<u8>)>) -> Result<Vec<Hash>, StoreError> {
        self.ensure_writable()?;
        crate::plan::refuse_plan_writes(&items)?;
        self.write_refs(items, RefWrite::Public)
    }

    /// `write` with the ref rules `how` names.
    fn write_refs(
        &mut self,
        items: Vec<(u8, Vec<u8>)>,
        how: RefWrite,
    ) -> Result<Vec<Hash>, StoreError> {
        crate::redaction::refuse_redaction_kinds(&items)?;
        self.write_checked(items, how)
    }

    /// `write` with the ref rules `how` names, for the store's own writers in other modules
    /// (`crate::sync_state`).
    pub(crate) fn write_refs_as(
        &mut self,
        items: Vec<(u8, Vec<u8>)>,
        how: RefWrite,
    ) -> Result<Vec<Hash>, StoreError> {
        self.write_refs(items, how)
    }

    /// The take's write (Task 11 is its caller): `write`, where a holder's
    /// `answer/tag-object:<hash>` names a TAG object in `items` or in the store (O11).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn write_take(
        &mut self,
        items: Vec<(u8, Vec<u8>)>,
    ) -> Result<Vec<Hash>, StoreError> {
        self.write_refs(items, RefWrite::Take)
    }

    /// Where a move's batch is prepared under this writer (`prepare_write`): the log's end and
    /// segment size, the sealed features and the store's mode.
    pub(crate) fn write_base(&self) -> Result<WriteBase, StoreError> {
        Ok(WriteBase {
            end: self.log.end(),
            segment_max: self.segment_max,
            features: self.features.clone(),
            mode: self.creation.mode,
        })
    }

    /// A move's write (`Store::move_canon`): the batch `prepared` holds, prepared over this
    /// store as it is now ([`Store::write_base`]), where a holder's `hub_canon` refs stand
    /// beside the move's objects and the first of them activates the feature in its batch. As
    /// in the take's write, the pushed objects may hold PLAN records (a holder keeps them with
    /// no `plan/` ref, which its ref families refuse). The move is one sealed batch of its own,
    /// held batches on or off: the caller refuses a move while one is open.
    ///
    /// It writes exactly the prepared frames, at the prepared places, and applies exactly the
    /// prepared index entries: `FORMAT` first lists the features the batch activates, then the
    /// frames and their marker are appended and synced, then indexed. A log that places a frame
    /// elsewhere than prepared fails the write. A failure rolls the log back to where it was
    /// and puts `FORMAT` back, as a failed `write` does.
    pub(crate) fn apply_prepared_write(
        &mut self,
        prepared: PreparedWrite,
    ) -> Result<(), StoreError> {
        self.ensure_writable()?;
        if self.poisoned {
            return Err(self.poisoned_err());
        }
        if self.open.is_some() {
            return Err(batch_open("before a move"));
        }
        let published = match &prepared.activated {
            Some(f) => self.publish_mirror(f)?,
            None => false,
        };
        let start = self.log.end();
        let result = self.append_prepared(&prepared);
        if result.is_ok() {
            self.writes += 1;
            if let Some(f) = prepared.activated {
                self.features = f;
            }
        }
        self.synced_unindexed = false;
        // nothing past `start` was acknowledged: discard it, as a failed `write` does
        if result.is_err() && self.roll_back(start) && published {
            self.restore_mirror();
        }
        result
    }

    /// The append, sync and index of [`Store::apply_prepared_write`], as `append_and_index`
    /// makes them for a write.
    fn append_prepared(&mut self, prepared: &PreparedWrite) -> Result<(), StoreError> {
        if prepared.frames.is_empty() {
            self.last_batch.clear();
            self.last_batch_end = self.log.end();
            return Ok(());
        }
        self.check_bound()?;
        let placed = self.log.append_batch(&prepared.frames)?;
        if placed != prepared.places {
            return Err(StoreError::Db(
                "the log placed a prepared batch elsewhere than it was prepared".into(),
            ));
        }
        self.refuse_twin_deltas(&prepared.entries)?;
        self.log.crash_point(CrashPoint::BeforeSync);
        self.log.sync()?;
        self.synced_unindexed = true;
        self.log.crash_point(CrashPoint::AfterSync);
        if self.take_index_fault() {
            return Err(StoreError::Db("injected index failure".into()));
        }
        self.index().apply(&prepared.entries, self.log.end())?;
        self.synced_unindexed = false;
        self.log.crash_point(CrashPoint::AfterIndex);
        self.acknowledge(
            prepared
                .frames
                .iter()
                .zip(&prepared.places)
                .map(|((kind, _), (_, hash))| (*kind, *hash))
                .collect(),
        );
        Ok(())
    }

    /// The ref rules of a write or seal of `items`, before anything is appended.
    fn check_refs(&self, items: &[(u8, Vec<u8>)], how: RefWrite) -> Result<(), StoreError> {
        self.check_mode_refs(items, how)?;
        crate::holder::refuse_upgrade_writes(items, how)
    }

    /// The mode and holder ref rules of [`Store::check_refs`] alone.
    fn check_mode_refs(&self, items: &[(u8, Vec<u8>)], how: RefWrite) -> Result<(), StoreError> {
        crate::holder::check_ref_writes(self.creation.mode, items, how, |k, h| self.has_kind(k, h))
    }

    /// `write` for the store's own checked writers: any kind, with the removed-hash refusal.
    pub(crate) fn write_guarded(
        &mut self,
        items: Vec<(u8, Vec<u8>)>,
    ) -> Result<Vec<Hash>, StoreError> {
        self.write_checked(items, RefWrite::Public)
    }

    /// `write` as one sealed batch of its own, held batches on or off (the foreign log,
    /// `crate::foreign`): a held batch that is open refuses it, and nothing is written.
    pub(crate) fn write_sealed(
        &mut self,
        items: Vec<(u8, Vec<u8>)>,
    ) -> Result<Vec<Hash>, StoreError> {
        if self.open.is_some() {
            return Err(StoreError::Refused(
                "a held batch is open: seal it before this write, which seals its own batch".into(),
            ));
        }
        let held = std::mem::replace(&mut self.held, false);
        let result = self.write(items);
        self.held = held;
        result
    }

    /// `write_guarded` with the ref rules `how` names.
    fn write_checked(
        &mut self,
        items: Vec<(u8, Vec<u8>)>,
        how: RefWrite,
    ) -> Result<Vec<Hash>, StoreError> {
        self.ensure_writable()?;
        if self.poisoned {
            return Err(self.poisoned_err());
        }
        self.check_refs(&items, how)?;
        // a held batch that holds a redaction apply takes only its seal: its TRANSITION is the
        // last data frame, and no copy of the content it removes can join it before the seal
        if self.held
            && self.open.as_ref().is_some_and(|o| {
                o.frames
                    .iter()
                    .any(|(k, _)| crate::codec::logical_kind(*k) == kinds::REDACTION_APPLY)
            })
        {
            return Err(StoreError::Refused(
                "the held batch holds a redaction apply: seal it before writing more".into(),
            ));
        }
        self.refuse_removed(&items)?;
        self.check_new_signatures(&items)?;
        // the upgrade's batch carries its own features ref, which names every feature its step
        // objects use (`commit_upgrade`): it activates nothing and never publishes FORMAT early
        let (items, activated, published) = if how == RefWrite::Upgrade {
            (items, None, false)
        } else {
            self.first_use(items, how)?
        };
        let start = self.log.end();
        let mut result = if self.held {
            self.append_held(items)
        } else {
            self.append_and_index(items)
        };
        // the caller's hashes are its own items': the features ref a first use added is not one
        if let (Ok(hashes), Some(_)) = (&mut result, &activated) {
            hashes.pop();
        }
        if result.is_ok() {
            self.writes += 1;
            // D-1ER84: an ordinary sealed write past the unmapped-byte threshold maps once its
            // batch is durable; the pass never changes this write's reply
            if let Some(f) = activated {
                if self.held && self.open.is_some() {
                    self.held_features = Some(f);
                } else {
                    self.features = f;
                }
            }
            if how == RefWrite::Public && !self.held && !self.no_map_pass {
                self.threshold_pass();
            }
        }
        if result.is_err() && how == RefWrite::Upgrade && self.synced_unindexed {
            // the upgrade's commit point is its marker's sync (D-WWAK7): its batch stays in the
            // log, and the index, which lacks it, is stale until `commit_upgrade_refs` rebuilds it
            self.stale_index = true;
            return result;
        }
        self.synced_unindexed = false;
        if result.is_err() {
            // nothing past `start` was acknowledged: discard it — including bytes a partial
            // append left past the end and a segment a failed roll left behind — so neither a
            // later write, a verify nor a reindex can see it. The frames of earlier writes of an
            // open held batch are before `start`, and stay open.
            // Only a confirmed rollback puts FORMAT back: a batch that stays in the log, marked
            // (its index update failed after the sync), uses what FORMAT lists now.
            if self.roll_back(start) && published {
                self.restore_mirror();
            }
        }
        result
    }

    /// The first use of a feature (D-WWAK7): when the new objects of `items` use features the
    /// store's manifest (or the open held batch's) does not name, `FORMAT` is made to list the
    /// merged manifest, then the merged manifest's `meta/store_features` ref joins `items`, so the
    /// batch that first uses a feature activates it. A batch that fails and rolls back appends
    /// neither, and its caller puts `FORMAT` back ([`Store::restore_mirror`]); one whose rollback
    /// fails keeps `FORMAT` as published. A `FORMAT` that lists more than the sealed log (a crash
    /// before the batch sealed) opens by the log's features, and the open puts it back. Returns the items, the merged manifest, if any, and whether `FORMAT` was
    /// rewritten.
    ///
    /// A move's batch (`RefWrite::Move`) that writes a holder's first `hub_canon` ref activates
    /// `hub_canon` the same way (D-DZDB7). A project's sync state batch or fetch
    /// (`RefWrite::Sync`, `RefWrite::Take`) that writes its first `meta/sync/` ref activates
    /// `sync_state` (D-3RSCW). No other write activates a feature by a ref.
    fn first_use(&self, items: Frames, how: RefWrite) -> Result<FirstUse, StoreError> {
        let current = self.held_features.as_ref().unwrap_or(&self.features);
        let (items, merged) =
            first_use_items(current, self.creation.mode, items, how, self.log.end())?;
        let Some(merged) = merged else {
            return Ok((items, None, false));
        };
        let published = self.publish_mirror(&merged)?;
        Ok((items, Some(merged), published))
    }

    /// Makes `FORMAT` list `features` before the batch that activates them seals, so no rdy
    /// that does not know them opens the store meanwhile. Returns whether it rewrote `FORMAT`.
    fn publish_mirror(&self, features: &StoreFeatures) -> Result<bool, StoreError> {
        let mirror = format::read_format_file(&self.dir)?;
        if mirror.is_some_and(|m| features.is_subset_of(&m)) {
            return Ok(false);
        }
        format::write_format_file(&self.dir, features)?;
        Ok(true)
    }

    /// Puts `FORMAT` back to the features of the sealed log and of the open held batch, after a
    /// batch that published more failed and was rolled back (D-WWAK7: the sealed log is the authority, and a failed
    /// first use never needs a newer rdy). Best effort: a `FORMAT` left ahead is the crash
    /// window's leftover, which the next open puts back.
    fn restore_mirror(&self) {
        let features = self.held_features.as_ref().unwrap_or(&self.features);
        if format::read_format_file(&self.dir)
            .ok()
            .flatten()
            .is_none_or(|m| m != *features)
        {
            let _ = format::write_format_file(&self.dir, features);
        }
    }

    /// `items` with what the store already holds left out, and the hash of every item.
    fn dedupe(&self, items: Vec<(u8, Vec<u8>)>) -> Result<(Vec<Hash>, Frames), StoreError> {
        dedupe_in(self.index(), items)
    }

    /// A write of a held batch: its frames join the open batch (the first write of a batch
    /// opens it, and may roll the segment), with no marker and no sync, and are indexed at once
    /// with a commit that is not durable. A redaction apply's frame is indexed as an object, but
    /// its mask is activated only by the seal (`seal_held_apply`), after the batch is synced.
    fn append_held(&mut self, items: Vec<(u8, Vec<u8>)>) -> Result<Vec<Hash>, StoreError> {
        let (hashes, batch) = self.dedupe(items)?;
        if batch.is_empty() {
            if self.open.is_none() {
                self.last_batch.clear();
                self.last_batch_end = self.log.end();
            }
            return Ok(hashes);
        }
        let placed = self.log.append_frames(&batch, self.open.is_none())?;
        // an apply's mask is not activated here: the shared index serves every reader, and the
        // apply authorizes nothing before its seal syncs it (`seal_held_apply` activates it then)
        let entries: Vec<IndexEntry> = self
            .placed_entries(&batch, &placed)?
            .into_iter()
            .filter(|e| !matches!(e, IndexEntry::RedactionApply { .. }))
            .collect();
        if self.take_index_fault() {
            return Err(StoreError::Db("injected index failure".into()));
        }
        self.index().apply(&entries, self.log.end())?;
        let open = self.open.get_or_insert(OpenBatch {
            start: placed[0].0,
            frames: vec![],
        });
        open.frames.extend(
            batch
                .iter()
                .zip(&placed)
                .map(|((k, _), (_, h))| (crate::codec::logical_kind(*k), *h)),
        );
        Ok(hashes)
    }

    /// Refuses a batch that would give a landing a second, different snapshot delta, before its
    /// sync (ISSUE-2445): `Index::apply` refuses it too, but only after the batch is durable,
    /// where a kill leaves a log whose replay fails. Compares each delta with the earlier ones of
    /// `entries` and with the indexed row, and gives `Index::apply`'s error.
    fn refuse_twin_deltas(&self, entries: &[IndexEntry]) -> Result<(), StoreError> {
        let mut seen: HashMap<Hash, Hash> = HashMap::new();
        for entry in entries {
            let IndexEntry::SnapshotDelta { landing, delta, .. } = entry else {
                continue;
            };
            let kept = match seen.get(landing) {
                Some(k) => Some(*k),
                None => self.index().snapshot_delta(landing)?.map(|(k, _)| k),
            };
            match kept {
                Some(k) if k != *delta => {
                    return Err(StoreError::Decode(format!(
                        "landing {landing}: expected exactly one snapshot delta"
                    )));
                }
                _ => {
                    seen.insert(*landing, *delta);
                }
            }
        }
        Ok(())
    }

    fn append_and_index(&mut self, items: Vec<(u8, Vec<u8>)>) -> Result<Vec<Hash>, StoreError> {
        // an apply seals only through `seal_apply_batch`, whose failures after the sync never
        // reach this path's rollback
        if items
            .iter()
            .any(|(k, _)| crate::codec::logical_kind(*k) == kinds::REDACTION_APPLY)
        {
            return Err(StoreError::Refused(
                "a redaction apply seals only through the checked apply writer".into(),
            ));
        }
        let (hashes, batch) = self.dedupe(items)?;
        if batch.is_empty() {
            self.last_batch.clear();
            self.last_batch_end = self.log.end();
            return Ok(hashes);
        }
        self.check_bound()?;
        let placed = self.log.append_batch(&batch)?;
        let entries = self.placed_entries(&batch, &placed)?;
        self.refuse_twin_deltas(&entries)?;
        self.log.crash_point(CrashPoint::BeforeSync);
        self.log.sync()?;
        self.synced_unindexed = true;
        self.log.crash_point(CrashPoint::AfterSync);
        if self.take_index_fault() {
            return Err(StoreError::Db("injected index failure".into()));
        }
        self.index().apply(&entries, self.log.end())?;
        self.synced_unindexed = false;
        self.log.crash_point(CrashPoint::AfterIndex);
        self.acknowledge(
            batch
                .iter()
                .zip(&placed)
                .map(|((kind, _), (_, hash))| (*kind, *hash))
                .collect(),
        );
        Ok(hashes)
    }

    /// Makes the index durable up to everything written so far: one durable index commit. Until
    /// then a kill or power loss leaves the durable index behind the log, which the next open
    /// catches up from the log.
    pub fn checkpoint(&mut self) -> Result<(), StoreError> {
        self.refuse_follower_write()?;
        self.checkpoint_index()
    }

    /// The work of [`Store::checkpoint`]: a follower's close runs it too, for its derived index.
    fn checkpoint_index(&mut self) -> Result<(), StoreError> {
        if self.open.is_some() {
            return Err(batch_open("before a checkpoint"));
        }
        if self.stale_index {
            return Err(poisoned_error());
        }
        self.log.crash_point(CrashPoint::BeforeCheckpoint);
        if std::mem::take(&mut self.faults.checkpoint) {
            return Err(StoreError::Db("injected checkpoint failure".into()));
        }
        self.index().checkpoint()?;
        self.log.crash_point(CrashPoint::AfterCheckpoint);
        self.pending = 0;
        self.checkpoints += 1;
        self.checkpoint_error = None;
        Ok(())
    }

    /// Checkpoints, and returns true, if frames were written since the last checkpoint and the
    /// last write was `CHECKPOINT_IDLE` or more before `now`; else does nothing and returns false.
    /// A failure is returned and also recorded (see `last_checkpoint_error`) until a checkpoint
    /// succeeds.
    pub fn checkpoint_if_idle(&mut self, now: Instant) -> Result<bool, StoreError> {
        self.refuse_follower_write()?;
        if self.open.is_some()
            || self.pending == 0
            || now.saturating_duration_since(self.last_write) < CHECKPOINT_IDLE
        {
            return Ok(false);
        }
        if let Err(e) = self.checkpoint() {
            self.checkpoint_error = Some(e.to_string());
            return Err(e);
        }
        Ok(true)
    }

    /// Closes the store cleanly: checkpoints the index, closes it, then removes the `index.open`
    /// sentinel, so the next open sees no kill. If the checkpoint fails, its error is returned and
    /// the sentinel stays: nothing acknowledged is lost (it is in the log), and the next open
    /// catches the index up. Dropping a store does the same and writes a failure to stderr.
    pub fn close(mut self) -> Result<(), StoreError> {
        self.close_once()
    }

    /// The clean close, once: later calls (and the drop after `close`) do nothing. A store whose
    /// open failed was never `opened`, so it leaves a previous kill's sentinel alone.
    fn close_once(&mut self) -> Result<(), StoreError> {
        if !std::mem::take(&mut self.opened) {
            return Ok(());
        }
        if self.log.is_read_only() {
            // nothing to seal, checkpoint or remove: the private index goes with its last reader
            drop(self.drop_index());
            return Ok(());
        }
        // an open held batch is sealed first, so a write left open is kept; a follower holds no
        // local batch and seals nothing
        let sealed = if matches!(self.shared.access, Access::Follower { .. }) {
            Ok(())
        } else {
            self.seal(vec![])
        };
        if self.open.is_some() || self.stale_index {
            // A pending removal's index holds what the removal erases: it is kept by a second
            // name, and zeroed and synced when the database below has closed onto it, before
            // that last name goes (D-6H0ZX; ruling task-7 Round 2, F2).
            if self.shared.pending.load(Ordering::Acquire) {
                let path = self.dir.join("index.redb");
                if let Err(e) = self.index().erase_on_close(&path) {
                    notice(&format!(
                        "rdy: the stale index file {} could not be kept for zeroing ({e}); it is removed without zeros",
                        path.display()
                    ));
                }
            }
            // The index holds entries of frames the log does not keep (a failed seal, or a batch
            // left open on a poisoned store), and a clean close of the database makes them
            // durable. So the file is removed first, and the removal is made durable; only then
            // does the database close, onto a file no name reaches. The next open rebuilds the
            // index from the log; the sentinel stays. If the removal fails, the database is never
            // closed cleanly: the next open then sees a kill, which drops those entries.
            let removed = remove_if_present(&self.dir.join("index.redb"))
                .and_then(|()| fsutil::sync_dir(&self.dir).map_err(Into::into));
            if let Err(e) = removed {
                std::mem::forget(self.reader.take());
                return Err(e);
            }
            let err = self.poisoned_err();
            drop(self.drop_index());
            self.log.crash_point(CrashPoint::StaleIndexClosed);
            sealed?;
            return Err(err);
        }
        sealed?;
        self.checkpoint_index()?;
        // The database is closed before the sentinel goes, so a kill during the close still
        // leaves the sentinel behind.
        drop(self.drop_index());
        match std::fs::remove_file(self.dir.join(INDEX_OPEN_SENTINEL)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Test hook: a write checkpoints once this many frames are pending.
    #[doc(hidden)]
    pub fn set_checkpoint_frames(&mut self, n: u64) {
        self.checkpoint_frames = n;
    }

    /// Test hook: the checkpoints this store has made.
    #[doc(hidden)]
    pub fn checkpoint_count(&self) -> u64 {
        self.checkpoints
    }

    /// Test hook: the frames written since the last checkpoint.
    #[doc(hidden)]
    pub fn pending_checkpoint_frames(&self) -> u64 {
        self.pending
    }

    /// Test hook: the next checkpoint fails.
    #[doc(hidden)]
    pub fn fail_next_checkpoint(&mut self) {
        self.faults.checkpoint = true;
    }

    /// Test hook: why the last checkpoint a write or `checkpoint_if_idle` attempted failed, until
    /// a checkpoint succeeds.
    #[doc(hidden)]
    pub fn last_checkpoint_error(&self) -> Option<&str> {
        self.checkpoint_error.as_deref()
    }

    /// Test hook: a duplicate of the lock file's descriptor, as a child process spawned while the
    /// store is open holds one until it execs.
    #[doc(hidden)]
    pub fn share_lock_descriptor_for_tests(&self) -> std::io::Result<File> {
        self._lock.0.0.try_clone()
    }

    /// Test hook: the end of the log.
    #[doc(hidden)]
    pub fn log_end(&self) -> Location {
        self.log.end()
    }

    /// Test hook: arms a crash point; the process aborts when a write or checkpoint reaches it.
    #[doc(hidden)]
    pub fn crash_at(&mut self, p: CrashPoint) {
        self.log.crash_at(Some(p));
    }

    /// Test hook: changes the segment size limit.
    #[doc(hidden)]
    pub fn set_segment_max(&mut self, max: u64) {
        self.log.set_max_len(max);
        self.segment_max = max;
    }

    /// Test hook: the next write's index update fails after its frames are appended.
    #[doc(hidden)]
    pub fn fail_next_index_apply(&mut self) {
        self.faults.index_apply = true;
    }

    /// Test hook: the index update of a later write fails after its frames are appended: the
    /// write after `writes` more successful (non-empty) writes.
    #[doc(hidden)]
    pub fn fail_index_apply_after(&mut self, writes: u32) {
        self.faults.index_apply_after = Some(writes);
    }

    /// Test hook: the next replay (a catch-up or a reindex) fails with "injected replay failure"
    /// before it indexes frame number `frames`, counting from 0.
    #[doc(hidden)]
    pub fn fail_next_replay_after(&mut self, frames: u64) {
        self.faults.replay_after = Some(frames);
    }

    /// Test hook: the next rollback of a failed write fails, poisoning the store.
    #[doc(hidden)]
    pub fn fail_next_rollback(&mut self) {
        self.faults.rollback = true;
    }

    /// Test hook: the next log sync fails, after the frames before it (and a batch's marker)
    /// were written.
    #[doc(hidden)]
    pub fn fail_next_sync(&mut self) {
        self.log.fail_next_sync();
    }

    /// Test hook: the next appended frame is written only in part, then the write fails.
    #[doc(hidden)]
    pub fn fail_next_append_after(&mut self, bytes: usize) {
        self.log.fail_next_append_after(bytes);
    }

    /// Test hook: the appends write `frames` frames whole, then the next one only in part
    /// (`bytes` bytes), and that write fails; `None` disarms it.
    #[doc(hidden)]
    pub fn fail_append_at_frame_for_tests(&mut self, at: Option<(usize, usize)>) {
        self.log.fail_append_at_frame(at);
    }

    /// Writes `value` as one object of `kind` (see `write`). A block or change that is a read
    /// projection is refused before it is serialized: `Redacted` when its marker names a request
    /// that removed it, `ProjectedWrite` for a forged or unmatched marker.
    ///
    /// A `BLOCK` takes a `Block`, and a `CHANGE` takes a `Change`, bare, boxed or as a `'static`
    /// reference. Any other value of those kinds is `Refused`, because its read identity cannot
    /// be checked and serialization would drop it.
    pub fn put<T: Serialize + 'static>(&mut self, kind: u8, value: &T) -> Result<Hash, StoreError> {
        self.ensure_writable()?;
        let any: &dyn std::any::Any = value;
        match typed_record(any) {
            TypedRecord::Block(block) => {
                if kind == kinds::CHANGE {
                    return Err(unchecked_put(kind));
                }
                self.refuse_block_projection(block)?;
            }
            TypedRecord::Change(change) => {
                if kind == kinds::BLOCK {
                    return Err(unchecked_put(kind));
                }
                self.refuse_projection(change)?;
            }
            TypedRecord::Other if kind == kinds::BLOCK || kind == kinds::CHANGE => {
                return Err(unchecked_put(kind));
            }
            TypedRecord::Other => {}
        }
        Ok(self.write(vec![crate::codec::item(kind, value)?])?[0])
    }

    /// Successful `write` calls since open (atom1: a landing is one).
    #[doc(hidden)]
    pub fn write_count(&self) -> u64 {
        self.writes
    }

    fn ref_items(&self, refs: Vec<(String, Vec<u8>)>) -> Vec<(u8, Vec<u8>)> {
        ref_items_at(self.log.end(), refs)
    }

    /// Writes refs in one batch. A `dismiss/` ref is refused: only `put_dismissal` writes one,
    /// and nothing rewrites it (FW-CH7). A `mention/` ref is refused: only `put_mention_review`
    /// writes one, with its review (FW-CV4). A `pair/` or `semantic/` ref is refused: only
    /// `put_verdict` and `put_tension_versions` write them, with their objects (plan M2e1). An
    /// `inbox/` ref is refused: only `put_inbox` writes one, after its checks (plan M2e2). An
    /// `answer/` or `pending/` ref is refused: only `put_answer` writes one, with its answer
    /// (plan Decision intake). A `meta/` ref is refused: only the store writes one (plan Export
    /// and clone, `crate::meta`). A `foreign/` ref is refused: only `put_foreign` writes one,
    /// with its entry (repo links, `crate::foreign`).
    ///
    /// The mode and holder ref rules (`crate::holder`) come before those refusals, so their exact
    /// errors are the same here as through `write` and the seals: `meta/store_mode` is `store
    /// mode cannot change`, and a ref a holder never holds is `a holder store cannot write ref`.
    pub fn set_refs(&mut self, refs: Vec<(String, Vec<u8>)>) -> Result<(), StoreError> {
        self.refuse_follower_write()?;
        let items = self.ref_items(refs.clone());
        // the mode and holder rules first; a `meta/` ref is refused below, before `write`
        self.check_mode_refs(&items, RefWrite::Public)?;
        // a `plan/` ref: only the plan writers write one, with its plan
        crate::plan::refuse_plan_writes(&items)?;
        if let Some((name, _)) = refs
            .iter()
            .find(|(name, _)| name.starts_with(crate::review::DISMISS_REF))
        {
            return Err(StoreError::Decode(format!(
                "ref {name:?} is a dismissal: only put_dismissal writes one, and nothing rewrites it"
            )));
        }
        if let Some((name, _)) = refs
            .iter()
            .find(|(name, _)| name.starts_with(crate::review::MENTION_REF))
        {
            return Err(StoreError::Decode(format!(
                "ref {name:?} is a mention review: only put_mention_review writes one"
            )));
        }
        if let Some((name, _)) = refs
            .iter()
            .find(|(name, _)| name.starts_with(crate::review::PAIR_REF))
        {
            return Err(StoreError::Decode(format!(
                "ref {name:?} is a verdict: only put_verdict writes one"
            )));
        }
        if let Some((name, _)) = refs
            .iter()
            .find(|(name, _)| name.starts_with(crate::review::SEMANTIC_REF))
        {
            return Err(StoreError::Decode(format!(
                "ref {name:?} is a semantic tension: only put_verdict and put_tension_versions write one"
            )));
        }
        if let Some((name, _)) = refs
            .iter()
            .find(|(name, _)| name.starts_with(crate::inbox::INBOX_REF))
        {
            return Err(StoreError::Decode(format!(
                "ref {name:?} is an inbox: only put_inbox writes one"
            )));
        }
        if let Some((name, _)) = refs.iter().find(|(name, _)| {
            name.starts_with(crate::answer::ANSWER_REF)
                || name.starts_with(crate::answer::PENDING_REF)
        }) {
            return Err(StoreError::Decode(format!(
                "ref {name:?} is an answer: only put_answer writes one"
            )));
        }
        if let Some((name, _)) = refs
            .iter()
            .find(|(name, _)| name.starts_with(crate::meta::META_REF))
        {
            return Err(StoreError::Decode(format!(
                "ref {name:?} is project metadata: only the store writes meta/ refs"
            )));
        }
        if let Some((name, _)) = refs
            .iter()
            .find(|(name, _)| name.starts_with(crate::foreign::FOREIGN_REF_PREFIX))
        {
            return Err(StoreError::Decode(format!(
                "ref {name:?} is a foreign source: only put_foreign writes one, with its entry"
            )));
        }
        self.write(items)?;
        Ok(())
    }

    /// Test hook: `set_refs` without its checks, to forge refs that fsck must catch.
    #[doc(hidden)]
    pub fn set_refs_unchecked_for_tests(
        &mut self,
        refs: Vec<(String, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        let items = self.ref_items(refs);
        self.write_refs(items, RefWrite::Unchecked)?;
        Ok(())
    }

    /// The hash `put_blob` would return for these bytes, without storing anything.
    pub fn blob_hash(bytes: &[u8]) -> Hash {
        let chunks: Vec<Hash> = bytes
            .chunks(CHUNK)
            .map(|c| Hash::of(&crate::codec::frame_latest(kinds::BLOB_CHUNK, c.to_vec()).1))
            .collect();
        crate::codec::encode_new(
            kinds::BLOB_MANIFEST,
            &BlobManifest {
                len: bytes.len() as u64,
                chunks,
            },
        )
        .hash()
    }

    pub fn put_blob(&mut self, bytes: &[u8]) -> Result<Hash, StoreError> {
        self.ensure_writable()?;
        let mut items: Vec<(u8, Vec<u8>)> = bytes
            .chunks(CHUNK)
            .map(|c| crate::codec::frame_latest(kinds::BLOB_CHUNK, c.to_vec()))
            .collect();
        let chunks: Vec<Hash> = items.iter().map(|(_, c)| Hash::of(c)).collect();
        items.push(crate::codec::item_new(
            kinds::BLOB_MANIFEST,
            &BlobManifest {
                len: bytes.len() as u64,
                chunks,
            },
        ));
        Ok(*self.write(items)?.last().expect("manifest hash"))
    }

    pub fn commit_change(
        &mut self,
        mut change: Change,
        refs: Vec<(String, Vec<u8>)>,
    ) -> Result<Hash, StoreError> {
        self.ensure_writable()?;
        let (mut items, change_pos) = self.change_frames(&mut change, None, &[])?;
        items.extend(self.ref_items(refs));
        Ok(self.write(items)?[change_pos])
    }
}

impl StoreReader {
    /// What the open of this reader's store permits; a reader keeps it after its store closes.
    pub fn access(&self) -> format::StoreAccess {
        match self.shared.access {
            Access::ReadWrite => format::StoreAccess::ReadWrite,
            Access::ReadOnly { .. } | Access::Follower { .. } | Access::PortSource => {
                format::StoreAccess::ReadOnly
            }
        }
    }

    /// `Follower` (E_STORE_FOLLOWER) when this reader's store is a follower: the part of the
    /// gate that also runs before a write's empty or idempotent fast return.
    pub(crate) fn refuse_follower_write(&self) -> Result<(), StoreError> {
        match self.shared.access {
            Access::Follower { repo_id } => Err(StoreError::Follower(repo_id)),
            _ => Ok(()),
        }
    }

    /// Test hook: the private index directory of a read-only store's readers.
    #[doc(hidden)]
    pub fn private_index_dir_for_tests(&self) -> Option<PathBuf> {
        self.shared
            ._hold
            .as_ref()
            .map(|h| h.dir.path().to_path_buf())
    }

    /// `ReadOnly` (E_STORE_READ_ONLY) when this reader's store permits reads only, and `Follower`
    /// (E_STORE_FOLLOWER) when it is a follower.
    pub fn ensure_writable(&self) -> Result<(), StoreError> {
        self.refuse_follower_write()?;
        match &self.shared.access {
            Access::ReadWrite | Access::Follower { .. } => Ok(()),
            Access::ReadOnly {
                feature,
                required_rdy,
            } => Err(StoreError::ReadOnly {
                feature: feature.clone(),
                required_rdy: required_rdy.clone(),
            }),
            Access::PortSource => Err(StoreError::PortSource),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.shared.dir
    }

    /// The open of the store this reader belongs to: the same for the store, its readers and
    /// their clones, and for no other open, whatever the path or the file identity of its
    /// directory (an identity is recycled once its directory is gone). A reader under a move
    /// overlay is of that overlay's generation, not of its holder's: a plan checked or prepared
    /// on it is trusted by neither the live holder nor another overlay.
    pub(crate) fn open_generation(&self) -> OpenGeneration {
        OpenGeneration {
            open: Arc::downgrade(&self.shared),
            overlay: self.overlay().map(Arc::downgrade),
        }
    }

    /// trk1: the tracking fields this reader's freeze checks use (see [`Store::set_tracking`]).
    pub fn tracking(&self) -> &Arc<Tracking> {
        &self.tracking
    }

    /// This reader with the tracking fields `t` in place of its own: the same index, epoch and
    /// masks. A check that passes its own pack reads with that pack's fields.
    pub fn with_tracking(&self, t: Tracking) -> StoreReader {
        StoreReader {
            tracking: Arc::new(t),
            ..self.clone()
        }
    }

    pub(crate) fn index(&self) -> &Index {
        &self.index
    }

    /// This reader under `overlay` (D-ZNZZK "The reads"): it reads the store as it will be once
    /// the prepared move is applied. Every index query, ref read and object read looks in the
    /// overlay first, then in the live store; a row the overlay removes hides the live row; a
    /// log place past the live end reads the overlay's frames. The reader writes nothing, and
    /// keeps this one's tracking fields, epoch and masks. The overlay is held by `Arc` and
    /// dropped with the last reader that holds it.
    ///
    /// An overlay sits on the index it was prepared over: when this reader's `indexed_upto` is
    /// not the overlay's [`MoveOverlay::checked_at`], it is refused (an internal invariant,
    /// `StoreError::Db`, never `E_STORE_FORMAT`), and a read under it refuses the same way once
    /// the live index moves on. A reader already under an overlay takes no second one.
    pub fn with_overlay(&self, overlay: Arc<MoveOverlay>) -> Result<StoreReader, StoreError> {
        if self.overlay().is_some() || self.index.has_overlay() {
            return Err(StoreError::Db(
                "a reader under a move overlay takes no second overlay".into(),
            ));
        }
        let live = self.index.indexed_upto()?;
        if live != overlay.checked_at() {
            return Err(crate::index::stale_overlay(overlay.checked_at(), live));
        }
        Ok(StoreReader {
            index: Arc::new(self.index.with_overlay(Arc::clone(overlay.index()))),
            log: LogView {
                shared: Arc::clone(&self.shared),
                overlay: Some(overlay),
            },
            ..self.clone()
        })
    }

    /// The move overlay this reader reads under, if any ([`StoreReader::with_overlay`]).
    pub fn overlay(&self) -> Option<&Arc<MoveOverlay>> {
        self.log.overlay.as_ref()
    }

    /// Where this reader's index has read the log to: the log end once its index caught up.
    /// Under a move overlay, the log end once the move is applied ([`MoveOverlay::end`]).
    pub fn indexed_upto(&self) -> Result<Location, StoreError> {
        self.index.indexed_upto()
    }

    /// Every table of the index as this reader reads it, by name, each with its rows in key
    /// order: `meta` and `diagrams` too (a test hook).
    #[doc(hidden)]
    pub fn index_tables_for_tests(&self) -> Result<crate::index::IndexTables, StoreError> {
        self.index.tables_for_tests()
    }

    /// The segments this reader reads by position: the live log, and past its end the frames of
    /// the move overlay this reader reads under, if any ([`StoreReader::with_overlay`]).
    pub(crate) fn segments(&self) -> &LogView {
        &self.log
    }

    /// The preview overlay of this reader, if it is a preview reader.
    pub(crate) fn preview(&self) -> Option<&crate::redaction::Preview> {
        self.preview.as_deref()
    }

    /// The redaction epoch of the reader family now (an Acquire load).
    pub fn redaction_epoch(&self) -> u64 {
        self.shared.epoch.load(Ordering::Acquire)
    }

    /// The redaction epoch this reader captured when it was taken.
    pub fn captured_redaction_epoch(&self) -> u64 {
        self.epoch
    }

    /// Whether this reader may serve a new response: its captured epoch is the family's
    /// (`RedactedState` when a redaction was applied since it was taken), and the store is not
    /// poisoned (the store's poisoned-handle error).
    pub fn check_redaction_epoch(&self) -> Result<(), StoreError> {
        self.refuse_pending()?;
        if self.epoch != self.redaction_epoch() {
            return Err(StoreError::RedactedState);
        }
        if self.shared.poisoned.load(Ordering::Acquire) {
            return Err(poisoned_error());
        }
        Ok(())
    }

    /// The most view names whose included set the store's readers keep ([`IncludedSets`]).
    pub const INCLUDED_SETS_MAX: usize = 64;

    /// The cached (head, set) of view `name`, if `included` has read one. The view sets this
    /// reader caches are the store's ([`IncludedSets`], bounded by view names), or its overlay's
    /// own, so a set read under an overlay never serves a reader of another state. An overlay's
    /// lives as long as one prepared move, which reads the views of one state.
    pub(crate) fn cached_set(&self, name: &str) -> Option<CachedSet> {
        match self.overlay() {
            Some(o) => o
                .sets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(name)
                .cloned(),
            None => self
                .shared
                .sets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(name),
        }
    }

    /// Caches `set` as view `name`'s included set at `head`.
    pub(crate) fn cache_set(&self, name: &str, head: Hash, set: Arc<Vec<Hash>>) {
        match self.overlay() {
            Some(o) => {
                o.sets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(name.to_string(), (head, set));
            }
            None => self
                .shared
                .sets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(name, (head, set)),
        }
    }

    /// The view names whose included set the store's readers keep, sorted (a test hook; reads
    /// none of them, so no name becomes more recently read).
    #[doc(hidden)]
    pub fn included_sets_for_tests(&self) -> Vec<String> {
        let sets = self.shared.sets.lock().unwrap_or_else(|e| e.into_inner());
        let mut names: Vec<String> = sets.by_name.keys().cloned().collect();
        names.sort();
        names
    }

    /// Calls `f(location, kind, hash, payload, next)` for every frame in `[from, upto)`, batch
    /// markers included, continuing through segment rolls. `upto` comes from the writer
    /// (`log_end()` or `last_batch_end()`), so the walk never meets a batch being appended.
    ///
    /// A frame whose payload an applied redaction removed stops the walk with `Redacted`: this
    /// walk hands out only original payloads. `for_each_record_from` walks past such frames.
    pub fn for_each_frame_from(
        &self,
        from: Location,
        upto: Location,
        mut f: impl FnMut(Location, u8, Hash, &[u8], Location) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.refuse_pending()?;
        let spans = self.index().redaction_spans_in(from, upto)?;
        if spans.is_empty() {
            return self
                .segments()
                .for_each_from(from, upto, |loc, kind, hash, payload, next| {
                    count_frame_read();
                    f(loc, kind, hash, payload, next)
                });
        }
        let holes = holes_of(&spans);
        self.segments()
            .for_each_view_from(from, upto, &holes, |loc, v, next| {
                count_frame_read();
                if let Some(s) = spans.get(&loc) {
                    return Err(StoreError::Redacted { request: s.request });
                }
                match v.payload {
                    Some(payload) => f(loc, v.kind, v.hash, payload, next),
                    None => Err(StoreError::corrupt_at(loc)),
                }
            })
    }

    /// The snapshot delta of `landing` and its location, if the index holds one: the first
    /// SNAPSHOT_DELTA frame that names it.
    pub fn snapshot_delta_of(
        &self,
        landing: &Hash,
    ) -> Result<Option<(Hash, Location)>, StoreError> {
        self.index().snapshot_delta(landing)
    }

    /// This reader's map cache and the tag of what it reads through: its index and its removal
    /// epoch. Readers of one store share the cache; an entry of another index or epoch is never
    /// served. A reader under a move overlay reads the overlay's own cache, tagged with the
    /// overlay, which no reader of another state reads.
    pub(crate) fn map_cache(&self) -> (&crate::snapshot::MapCache, crate::snapshot::CacheTag) {
        if let Some(o) = self.overlay() {
            return (
                &o.maps,
                crate::snapshot::CacheTag {
                    source: Arc::as_ptr(o) as usize as u64,
                    epoch: self.epoch,
                },
            );
        }
        (
            &self.shared.maps,
            crate::snapshot::CacheTag {
                source: Arc::as_ptr(&self.index) as usize as u64,
                epoch: self.epoch,
            },
        )
    }

    /// The entries and bytes the store's map cache holds (a test hook).
    #[doc(hidden)]
    pub fn map_cache_stats_for_tests(&self) -> (usize, usize) {
        self.shared.maps.stats()
    }

    /// Sets the store's map cache budget in bytes, evicting the oldest entries past it (a test
    /// hook; production keeps [`crate::snapshot::MAP_CACHE_BYTES`]).
    #[doc(hidden)]
    pub fn set_map_cache_budget_for_tests(&self, bytes: usize) {
        self.shared.maps.set_budget(bytes);
    }

    /// Empties the store's map cache, as a reopen does (a test hook).
    #[doc(hidden)]
    pub fn clear_map_cache_for_tests(&self) {
        self.shared.maps.clear();
    }

    /// A test hook for histories written before the delta writer: while `on`, a landing that
    /// has a snapshot delta reads its map by the fold, as if its SNAPSHOT were not held. A
    /// landing with no delta still reads its SNAPSHOT. It empties the map cache.
    #[doc(hidden)]
    pub fn fold_held_snapshots_for_tests(&self, on: bool) {
        self.shared.fold_held.store(on, Ordering::Relaxed);
        self.shared.maps.clear();
    }

    /// Whether [`StoreReader::fold_held_snapshots_for_tests`] is on.
    pub(crate) fn folds_held_snapshots(&self) -> bool {
        self.shared.fold_held.load(Ordering::Relaxed)
    }

    /// The first object written with hash `h`, whatever its kind, and that kind. A payload a
    /// redaction removed is `Redacted`, never a valid object.
    pub fn get_raw(&self, h: &Hash) -> Result<(u8, Vec<u8>), StoreError> {
        self.refuse_pending()?;
        let loc = self.index().object(h)?.ok_or(StoreError::NotFound(*h))?;
        if let Some(request) = self.mask_at(&loc)? {
            return Err(StoreError::Redacted { request });
        }
        self.read_object(h, loc)
    }

    /// Reads the frame at `loc`, which the index says holds an object with hash `h`.
    fn read_object(&self, h: &Hash, loc: Location) -> Result<(u8, Vec<u8>), StoreError> {
        self.refuse_pending()?;
        self.shared.frames_read.fetch_add(1, Ordering::Relaxed);
        count_frame_read();
        let (kind, found, payload) = self.segments().read_hashed(loc)?;
        if found != *h {
            return Err(StoreError::Decode(format!(
                "the index places {h} at {loc:?}, which holds {found}; run rdy reindex"
            )));
        }
        Ok((kind, payload))
    }

    /// The body of the object of `kind` with hash `h` (kind1), in whatever encoding it was
    /// written ([`StoreReader::get_body`]). A payload a redaction removed is `Redacted`.
    pub fn get_kind(&self, kind: u8, h: &Hash) -> Result<Vec<u8>, StoreError> {
        self.get_body(kind, h)
    }

    /// The stored payload length of the object of logical kind `kind` with hash `h`, read from
    /// its frame header alone: no payload is read or allocated.
    pub fn stored_len(&self, kind: u8, h: &Hash) -> Result<u64, StoreError> {
        self.refuse_pending()?;
        let loc = self
            .index()
            .typed(kind, h)?
            .ok_or(StoreError::NotFound(*h))?;
        match self.segments().header(loc)? {
            Some((len, _, found)) if found == *h => Ok(u64::from(len)),
            _ => Err(StoreError::Decode(format!(
                "the index places {h} at {loc:?}, which does not hold it; run rdy reindex"
            ))),
        }
    }

    /// [`StoreReader::get_kind`] with the frame's raw kind: the stored payload of the object of
    /// logical kind `kind` with hash `h`, as `crate::codec` splits it.
    pub fn get_kind_raw(&self, kind: u8, h: &Hash) -> Result<(u8, Vec<u8>), StoreError> {
        self.refuse_pending()?;
        let loc = self
            .index()
            .typed(kind, h)?
            .ok_or(StoreError::NotFound(*h))?;
        let mask = self.mask_at(&loc)?;
        self.kind_raw_at(kind, h, loc, mask)
    }

    /// One read transaction of this reader's index, which a closure walk owns to its return.
    pub(crate) fn read_for_closure(&self) -> Result<crate::index::IndexRead, StoreError> {
        self.index().read_for_closure()
    }

    /// [`StoreReader::get_kind_raw`] of the frame at `loc`, which `read` found for `kind` and
    /// `h`: the same pending check, mask (read in `read`, then this reader's preview),
    /// frame-read count, hashed read and kind match. The location saves only the lookup.
    pub(crate) fn get_kind_raw_in(
        &self,
        read: &crate::index::IndexRead,
        kind: u8,
        h: &Hash,
        loc: Location,
    ) -> Result<(u8, Vec<u8>), StoreError> {
        self.refuse_pending()?;
        let mask = match read.redaction_span_at(&loc)? {
            Some(s) => Some(s.request),
            // a preview reader's own masks: read as `mask_at` reads them
            None if self.preview().is_some() => self.mask_at(&loc)?,
            None => None,
        };
        self.kind_raw_at(kind, h, loc, mask)
    }

    /// The tail of [`StoreReader::get_kind_raw`]: the frame at `loc` unless `mask` names the
    /// request that removed it, checked against `h` and `kind`.
    fn kind_raw_at(
        &self,
        kind: u8,
        h: &Hash,
        loc: Location,
        mask: Option<Hash>,
    ) -> Result<(u8, Vec<u8>), StoreError> {
        if let Some(request) = mask {
            return Err(StoreError::Redacted { request });
        }
        let (raw, payload) = self.read_object(h, loc)?;
        let found_kind = crate::codec::logical_kind(raw);
        if found_kind != kind {
            return Err(StoreError::Decode(format!(
                "the index places a kind {kind} object {h} at {loc:?}, which holds kind {found_kind}; run rdy reindex"
            )));
        }
        Ok((raw, payload))
    }

    /// The store's features ([`StoreReader::store_features`]), its ref read in `read`.
    pub(crate) fn store_features_in(
        &self,
        read: &crate::index::IndexRead,
    ) -> Result<crate::format::StoreFeatures, StoreError> {
        match read.get_ref(crate::format::REF_STORE_FEATURES)? {
            Some(v) => crate::format::decode_features(&v),
            None => Err(crate::format::ManifestError("invalid JSON".into()).store_error()),
        }
    }

    /// The store's mode ([`StoreReader::mode`]), its ref read in `read`.
    pub(crate) fn mode_in(
        &self,
        read: &crate::index::IndexRead,
    ) -> Result<crate::holder::StoreMode, StoreError> {
        crate::holder::decode_mode(read.get_ref(crate::holder::REF_STORE_MODE)?.as_deref())
    }

    /// Counts one walk of the typed table ([`StoreReader::kind_walks`]) that a closure read
    /// made in its own transaction.
    pub(crate) fn note_kind_walk(&self) {
        self.shared.kind_walks.fetch_add(1, Ordering::Relaxed);
    }

    /// The body of the object of logical kind `kind` with hash `h`: its stored payload less a
    /// versioned record's version (`crate::codec`), for a reader that decodes it as the current
    /// type.
    pub fn get_body(&self, kind: u8, h: &Hash) -> Result<Vec<u8>, StoreError> {
        Ok(self.get_versioned_body(kind, h)?.1)
    }

    /// [`StoreReader::get_body`] with the frame's encoding version: what a reader needs to decode
    /// the body of a kind whose encodings differ in shape (`crate::codec::decode_bounded_split`).
    pub fn get_versioned_body(&self, kind: u8, h: &Hash) -> Result<(u16, Vec<u8>), StoreError> {
        let (raw, mut payload) = self.get_kind_raw(kind, h)?;
        let o = crate::codec::split_stored(raw, &payload)?;
        let (version, at) = (o.version, payload.len() - o.body.len());
        payload.drain(..at);
        Ok((version, payload))
    }

    /// The object of `kind` with hash `h`, decoded through its encoding (`crate::codec`).
    pub fn get_typed<T: DeserializeOwned + 'static>(
        &self,
        kind: u8,
        h: &Hash,
    ) -> Result<T, StoreError> {
        // a plan hydrates through the one plan fold, which reads frames, never this method
        if kind == kinds::PLAN
            && std::any::TypeId::of::<T>() == std::any::TypeId::of::<rdy_model::Plan>()
        {
            let plan = crate::plan_record::fold(h, &self.plan_frames_read())
                .map_err(crate::plan_record::FoldError::into_store)?;
            let any: Box<dyn std::any::Any> = Box::new(plan);
            return any
                .downcast::<T>()
                .map(|b| *b)
                .map_err(|_| StoreError::Decode("a plan does not decode as this type".into()));
        }
        let (raw, payload) = self.get_kind_raw(kind, h)?;
        crate::codec::decode_record(raw, &payload)
    }

    /// The object of `kind` with hash `h`, decoded; an object of another kind with that hash is
    /// named as what it is (`{h} is not a {what} (object kind {k})`), never decoded as `T`.
    pub(crate) fn get_named<T: DeserializeOwned + 'static>(
        &self,
        kind: u8,
        what: &str,
        h: &Hash,
    ) -> Result<T, StoreError> {
        match self.get_typed(kind, h) {
            Err(StoreError::NotFound(_)) if self.has(h)? => {
                let (k, _) = self.get_raw(h)?;
                Err(StoreError::Decode(format!(
                    "{h} is not a {what} (object kind {k})"
                )))
            }
            r => r,
        }
    }

    /// The change with id `h` (repr1). A change a redaction removed reads as its projection: its
    /// residue, with its original id, audit fields and op order, each op's block read by its
    /// original version (the block, or its stub).
    pub fn change(&self, h: &Hash) -> Result<Change, StoreError> {
        match self.get_named(kinds::CHANGE, "change", h) {
            Err(StoreError::Redacted { request }) => self.change_projection(h, request),
            r => r,
        }
    }

    /// The proposal version with id `h` (repr1).
    pub fn proposal(&self, h: &Hash) -> Result<Proposal, StoreError> {
        self.get_named(kinds::PROPOSAL, "proposal", h)
    }

    /// The landing with id `h` (repr1).
    pub fn landing(&self, h: &Hash) -> Result<LandingRecord, StoreError> {
        self.get_named(kinds::LANDING, "landing", h)
    }

    /// Where the log holds landing `h`: an index lookup that reads no frame. A landing is written
    /// after the landing it follows (its `prev`), and dump, load and reindex keep the log order,
    /// so these order canon's landings as the chain does. Two landings never share one; the
    /// clock plays no part.
    pub fn landing_location(&self, h: &Hash) -> Result<Location, StoreError> {
        self.index()
            .typed(kinds::LANDING, h)?
            .ok_or(StoreError::NotFound(*h))
    }

    /// Where the log holds change `h`: an index lookup that reads no frame. Dump, load and
    /// reindex keep the log order, so these order changes as they were written.
    pub fn change_location(&self, h: &Hash) -> Result<Location, StoreError> {
        self.index()
            .typed(kinds::CHANGE, h)?
            .ok_or(StoreError::NotFound(*h))
    }

    /// The capacity counts the index derives (TASK-2340): the distinct portable objects stored
    /// and the sum of their object links, as the holder check of this store's features counts
    /// them (`Index::holder_counts_under`). Upper bounds of what the holder check reads; a
    /// reindex rebuilds them from the log.
    pub fn holder_counts(&self) -> Result<(u64, u64), StoreError> {
        let features = crate::snapshot::held_features(self)?;
        self.index().holder_counts_under(&features)
    }

    /// The chain depth of landing `landing` the index derives (TASK-2340): one with no `prev`,
    /// else its `prev`'s plus one, whatever order the chain's frames were indexed in. None when
    /// the index does not hold the landing, or does not hold every landing of its chain.
    pub fn landing_depth(&self, landing: &Hash) -> Result<Option<u64>, StoreError> {
        self.index().landing_depth(landing)
    }

    /// Whether an object of `kind` with hash `h` is stored: an index lookup that reads no frame.
    pub fn has_kind(&self, kind: u8, h: &Hash) -> Result<bool, StoreError> {
        Ok(self.index().typed(kind, h)?.is_some())
    }

    /// Whether the log holds an object of `kind` with hash `h` before `end` (a published
    /// state's log end): [`StoreReader::has_kind`] less a frame of a batch that is still open or
    /// was sealed after that state. An index lookup that reads no frame.
    pub fn has_kind_before(&self, kind: u8, h: &Hash, end: Location) -> Result<bool, StoreError> {
        Ok(self.index().typed(kind, h)?.is_some_and(|at| at < end))
    }

    /// The landing whose frame first carried `change` in log order, of those the log holds
    /// before `before` (all for None), on canon or not: a history reader's carrier, as the log
    /// stood at its bound. [`StoreReader::landing_of`] is current canon's instead.
    pub fn first_carrier(
        &self,
        change: &Hash,
        before: Option<Location>,
    ) -> Result<Option<Hash>, StoreError> {
        self.index().first_carrier(change, before)
    }

    /// The place in the log of the object of `kind` with hash `h`, from the index alone.
    pub fn kind_location(&self, kind: u8, h: &Hash) -> Result<Option<Location>, StoreError> {
        self.index().typed(kind, h)
    }

    /// The place in the log of the first frame written with hash `h`, of whatever kind, from
    /// the index alone.
    pub fn object_location(&self, h: &Hash) -> Result<Option<Location>, StoreError> {
        self.index().object(h)
    }

    /// The frame at `loc`, a frame start the index gave, read by its header alone (no payload
    /// is read): `Dropped` when the index's active mask holds it, as
    /// [`StoreReader::for_each_record_from`] reads the log's own authorization (a preview plays
    /// no part), else `Present`. A masked frame whose header no longer names its span is
    /// `RedactionCorrupt` at `loc`; no frame there is `Decode`.
    pub fn frame_at(&self, loc: Location) -> Result<FrameAt, StoreError> {
        self.refuse_pending()?;
        count_frame_read();
        let Some((len, kind, hash)) = self.segments().header(loc)? else {
            return Err(StoreError::Decode(format!(
                "the index places a frame at {loc:?}, which the log does not hold; run rdy reindex"
            )));
        };
        // a hole is known by its logical kind; it keeps its header's raw kind
        match self.index().redaction_span_at(&loc)? {
            None => Ok(FrameAt::Present { kind, hash }),
            Some(s)
                if (len, crate::codec::logical_kind(kind), hash)
                    == (s.span.len, s.span.kind, s.span.hash) =>
            {
                Ok(FrameAt::Dropped { kind, hash })
            }
            Some(_) => Err(StoreError::corrupt_at(loc)),
        }
    }

    /// Log frames read so far by `visit_carried`.
    #[doc(hidden)]
    pub fn carried_frames_read(&self) -> u64 {
        self.shared.carried_frames_read.load(Ordering::Relaxed)
    }

    /// Counts one log frame read by `visit_carried`.
    pub(crate) fn note_carried_frame_read(&self) {
        self.shared
            .carried_frames_read
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Holds one read transaction of this reader's index for the calling thread until the guard
    /// drops: every query the thread makes through a handle of the index reads in it, so the
    /// parts of one read see one state of the index and begin no transaction of their own. A
    /// query after a removal applied begins its own, as without the hold. It is for a read: a
    /// thread must not write the index under it and read the write back.
    pub fn hold_index_read(&self) -> Result<crate::index::HeldRead, StoreError> {
        self.index().hold_read(&self.shared.epoch)
    }

    /// Read transactions this reader's index has begun so far (a test hook).
    #[doc(hidden)]
    pub fn index_read_transactions(&self) -> u64 {
        self.index().read_transactions()
    }

    /// Object frames read so far by `get_raw` and `get_kind`.
    #[doc(hidden)]
    pub fn frames_read(&self) -> u64 {
        self.shared.frames_read.load(Ordering::Relaxed)
    }

    pub fn get<T: DeserializeOwned + 'static>(&self, h: &Hash) -> Result<T, StoreError> {
        let (raw, payload) = self.get_raw(h)?;
        crate::codec::decode_record(raw, &payload)
    }

    pub fn has(&self, h: &Hash) -> Result<bool, StoreError> {
        Ok(self.index().object(h)?.is_some())
    }

    /// The block version `version`. A version a redaction removed reads as its stub: id, type,
    /// parent, order and the recorded identity, body `Content removed.`.
    ///
    /// The `BLOCK` frame is read and masked by kind, so an earlier object of another kind with
    /// the same bytes never stands in for a removed version. With no `BLOCK` frame of that hash,
    /// the first object with it is decoded, as before redaction existed.
    pub fn get_block(&self, version: &Hash) -> Result<Block, StoreError> {
        let read = match self.get_kind_raw(kinds::BLOCK, version) {
            // the first object with that hash, read as a block's encoding-zero body, as before
            // redaction existed
            Err(StoreError::NotFound(_)) => self
                .get_raw(version)
                .map(|(_, payload)| (kinds::BLOCK, payload)),
            r => r,
        };
        match read {
            Ok((raw, payload)) => crate::codec::decode_record(raw, &payload),
            Err(StoreError::Redacted { request }) => self.block_projection(version, request),
            Err(e) => Err(e),
        }
    }

    pub fn get_ref(&self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.index().get_ref(name)
    }

    pub fn refs_with_prefix(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        let refs = self.index().refs_with_prefix(prefix)?;
        self.shared
            .refs_read
            .fetch_add(refs.len() as u64, Ordering::Relaxed);
        Ok(refs)
    }

    /// The `open/<view>` refs that name an open proposal, with their values (see
    /// `Index::open_proposal_refs`): what `refs_with_prefix("open/")` gives less the empty refs
    /// of the views whose proposal landed.
    pub fn open_proposal_refs(&self) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        let refs = self.index().open_proposal_refs()?;
        self.shared
            .refs_read
            .fetch_add(refs.len() as u64, Ordering::Relaxed);
        Ok(refs)
    }

    /// Ref entries read so far by `refs_with_prefix` and `open_proposal_refs`.
    #[doc(hidden)]
    pub fn refs_read(&self) -> u64 {
        self.shared.refs_read.load(Ordering::Relaxed)
    }

    /// Walks of the whole typed table by [`StoreReader::for_each_object_of`] so far, by every
    /// reader of this store (a test hook).
    #[doc(hidden)]
    pub fn kind_walks(&self) -> u64 {
        self.shared.kind_walks.load(Ordering::Relaxed)
    }

    /// How many refs start with `prefix`, without reading their values.
    pub fn count_refs(&self, prefix: &str) -> Result<usize, StoreError> {
        self.index().count_refs(prefix)
    }

    /// Whether `h` names a blob in this store: a manifest-kind object, which only `put_blob`
    /// writes. One index lookup; it reads no frame.
    pub fn has_blob(&self, h: &Hash) -> Result<bool, StoreError> {
        self.has_kind(kinds::BLOB_MANIFEST, h)
    }

    /// The state of blob `h` from its manifest and the redaction masks alone: no chunk is read.
    /// A manifest that is not what `put_blob` writes is the byte read's own error.
    pub fn blob_state(&self, h: &Hash) -> Result<BlobState, StoreError> {
        if !self.has_blob(h)? {
            return Ok(BlobState::Missing);
        }
        match self.blob_manifest(h) {
            Ok(_) => Ok(BlobState::Readable),
            Err(StoreError::Redacted { request }) => Ok(BlobState::Removed(request)),
            Err(e) => Err(e),
        }
    }

    pub fn get_blob(&self, h: &Hash) -> Result<Vec<u8>, StoreError> {
        let m = self.blob_manifest(h)?;
        // one buffer of the blob's length (TASK-2307): grown chunk by chunk, a blob of more than
        // one chunk ended in a buffer of up to twice its length, which a live site build keeps
        let mut out = Vec::with_capacity(usize::try_from(m.len.min(MAX_BLOB_BYTES)).unwrap_or(0));
        self.read_blob(h, &m, &mut |chunk| out.extend_from_slice(chunk))?;
        Ok(out)
    }

    /// Checks blob `h` by the rules a read keeps (`read_blob`), keeping no chunk: true when every
    /// rule holds, false when an authorized removal masks the manifest or a chunk (the removal's
    /// own checks cover it). Any other failure is the read's.
    ///
    /// `lens` holds the length of each chunk already read, across every blob one check reaches:
    /// a chunk is read once, however many positions or manifests list it, and each position is
    /// checked against its length.
    pub(crate) fn check_blob(
        &self,
        h: &Hash,
        lens: &mut HashMap<Hash, u64>,
    ) -> Result<bool, StoreError> {
        let m = match self.blob_manifest(h) {
            Ok(m) => m,
            Err(StoreError::Redacted { .. }) => return Ok(false),
            Err(e) => return Err(e),
        };
        let mut left = m.len;
        for c in &m.chunks {
            let len = match lens.get(c) {
                Some(&len) => len,
                None => {
                    let len = self.blob_chunk(c)?.len() as u64;
                    lens.insert(*c, len);
                    len
                }
            };
            left = check_chunk_len(h, left, len)?;
        }
        Ok(true)
    }

    /// Hands each chunk of blob `h`, whose manifest `m` was checked against what `put_blob`
    /// writes ([`Self::blob_manifest`]), to `sink` in order. Nothing is read before the manifest
    /// is known to be canonical.
    fn read_blob(
        &self,
        h: &Hash,
        m: &BlobManifest,
        sink: &mut dyn FnMut(&[u8]),
    ) -> Result<(), StoreError> {
        let mut left = m.len;
        for c in &m.chunks {
            let bytes = self.blob_chunk(c)?;
            left = check_chunk_len(h, left, bytes.len() as u64)?;
            sink(&bytes);
        }
        Ok(())
    }

    /// The manifest of blob `h`, checked as `put_blob` writes it: a manifest-kind object, its own
    /// canonical encoding, with no masked manifest or chunk, and the chunk count its length
    /// gives. No chunk is read.
    fn blob_manifest(&self, h: &Hash) -> Result<BlobManifest, StoreError> {
        let (raw, payload) = match self.get_kind_raw(kinds::BLOB_MANIFEST, h) {
            Ok(p) => p,
            // kind1: an object of another kind with this hash is never the blob
            Err(StoreError::NotFound(_)) if self.has(h)? => {
                let (kind, _) = self.get_raw(h)?;
                return Err(StoreError::Decode(format!(
                    "{h} is not a blob (object kind {kind})"
                )));
            }
            Err(e) => return Err(e),
        };
        let o = crate::codec::split_stored(raw, &payload)?;
        let m: BlobManifest = crate::codec::decode_split(&o)?;
        // postcard ignores trailing bytes; a manifest that is not its own canonical encoding
        // is not what `put_blob` wrote, and would not re-import under its own name
        if encode(&m) != o.body {
            return Err(StoreError::Decode(format!(
                "{h} is not a canonical blob manifest"
            )));
        }
        // a blob a redaction selected, or one with a removed chunk, is unavailable
        if let Some(e) = self.blob_mask(h, &m)? {
            return Err(e);
        }
        // the chunk count `put_blob` would produce, checked before anything is allocated or read
        if m.chunks.len() as u64 != m.len.div_ceil(CHUNK as u64) {
            return Err(StoreError::Decode(format!(
                "blob {h} lists {} chunks for {} bytes",
                m.chunks.len(),
                m.len
            )));
        }
        Ok(m)
    }

    /// The bytes of chunk `c`: the chunk-kind object, or failing that any object with the
    /// chunk's hash. A chunk written before kind1 may have deduped into a block or snapshot of
    /// the same bytes, and the hash proves the bytes.
    fn blob_chunk(&self, c: &Hash) -> Result<Vec<u8>, StoreError> {
        match self.get_kind(kinds::BLOB_CHUNK, c) {
            Err(StoreError::NotFound(_)) => Ok(self.get_raw(c)?.1),
            r => r,
        }
    }

    /// The change that carried `version` into canon. Of its producers that have landed, those
    /// that their landing carries itself come before those that read landed only through a replay
    /// (`replayed_from`). Then the one whose landing was written first wins, then the smallest
    /// hash. When none has landed, the one written first wins. A version two changes wrote
    /// identically has two producers; a side from canon names the one canon got it from. A
    /// replay and its source are two such producers, and canon carries the replay.
    pub fn producer(&self, version: &Hash) -> Result<Option<Hash>, StoreError> {
        let all = self.index().producers(version)?;
        if all.len() <= 1 {
            return Ok(all.first().copied());
        }
        let at = |kind: u8, h: &Hash| -> Result<Location, StoreError> {
            self.index().typed(kind, h)?.ok_or(StoreError::NotFound(*h))
        };
        // (read landed only through a replay, the landing's location, the change)
        let mut landed: Option<(bool, Location, Hash)> = None;
        for c in &all {
            if let Some(l) = self.index().landing_of(c)? {
                let replayed = !self.index().carries(&l, c)?;
                let key = (replayed, at(kinds::LANDING, &l)?, *c);
                landed = Some(landed.map_or(key, |k| k.min(key)));
            }
        }
        if let Some((_, _, c)) = landed {
            return Ok(Some(c));
        }
        let mut first: Option<(Location, Hash)> = None;
        for c in &all {
            let key = (at(kinds::CHANGE, c)?, *c);
            first = Some(first.map_or(key, |k| k.min(key)));
        }
        Ok(first.map(|(_, c)| c))
    }

    /// For each of `blocks` that canon removed at or before landing `head`, the change that
    /// removed it most recently: of the deletes of it that landed by then, those of the latest
    /// landing whose state lacks the block while the state before it held it (of one landing's,
    /// those the landing carries itself before those that read landed only through a replay,
    /// then the smallest hash). A delete that landed after the block was already gone removed
    /// nothing and is never the one. None for a block with no such landing, and for all with no
    /// `head`.
    /// A merge onto `head`'s state names it as the side of a block that state lacks, and a
    /// re-create committed on that base depends on it, so the two agree.
    pub fn deleters_at<'a>(
        &self,
        blocks: impl IntoIterator<Item = &'a BlockId>,
        head: Option<&Hash>,
    ) -> Result<HashMap<BlockId, Hash>, StoreError> {
        let Some(head) = head else {
            return Ok(HashMap::new());
        };
        let rows = self.index().deleter_rows(blocks)?;
        self.removers(rows, head)
    }

    /// The `deleter` lookup of a merge onto `base`, the state of landing `at`: `deleters_at(at)`
    /// for each of `blocks` (the blocks the merged changes write) that `base` lacks. One index
    /// read when none of them was ever deleted.
    pub fn merge_deleters<'a>(
        &self,
        at: Option<&Hash>,
        base: &StateSnapshot,
        blocks: impl IntoIterator<Item = &'a BlockId>,
    ) -> Result<HashMap<BlockId, Hash>, StoreError> {
        self.deleters_at(
            blocks.into_iter().filter(|b| !base.blocks.contains_key(*b)),
            at,
        )
    }

    /// Whether any of `blocks` has a change that deletes it, landed or not: one index read.
    pub fn ever_deleted<'a>(
        &self,
        blocks: impl IntoIterator<Item = &'a BlockId>,
    ) -> Result<bool, StoreError> {
        Ok(!self.index().deleter_rows(blocks)?.is_empty())
    }

    /// For each of `blocks` that a landing of a chain removed, the change that removed it most
    /// recently on that chain: of the deletes of it that landings of the chain carry, those of
    /// the landing nearest the chain's head whose state lacks the block while the state before it
    /// held it (of one landing's, the smallest hash). `position` gives each landing of the chain
    /// its distance from the head (0 for the head). Unlike [`StoreReader::deleters_at`], it reads
    /// no landed row and no log position: only the chain's own landings count, whatever canon is
    /// now and whatever the log holds after them. None for a block no landing of the chain
    /// removed.
    pub fn deleters_on_chain<'a>(
        &self,
        blocks: impl IntoIterator<Item = &'a BlockId>,
        position: &HashMap<Hash, usize>,
    ) -> Result<HashMap<BlockId, Hash>, StoreError> {
        let mut out = HashMap::new();
        let mut states: HashMap<Option<Hash>, StateSnapshot> = HashMap::new();
        for block in blocks {
            if out.contains_key(block) {
                continue;
            }
            // the landings of the chain that carry a delete of `block`, nearest the head first
            let mut landings: BTreeMap<usize, (Hash, Vec<Hash>)> = BTreeMap::new();
            for c in self.index().deleters(block)? {
                for l in self.index().carriers(&c)? {
                    if let Some(&at) = position.get(&l) {
                        landings.entry(at).or_insert((l, vec![])).1.push(c);
                    }
                }
            }
            for (l, deletes) in landings.into_values() {
                let rec = self.landing(&l)?;
                let gone = !self
                    .state_cached(&mut states, Some(l))?
                    .blocks
                    .contains_key(block);
                if gone
                    && self
                        .state_cached(&mut states, rec.prev)?
                        .blocks
                        .contains_key(block)
                {
                    out.insert(block.clone(), *deletes.iter().min().expect("one delete"));
                    break;
                }
            }
        }
        Ok(out)
    }

    /// `deleters_at` for one block.
    pub fn deleter_at(
        &self,
        block: &BlockId,
        head: Option<&Hash>,
    ) -> Result<Option<Hash>, StoreError> {
        Ok(self.deleters_at([block], head)?.remove(block))
    }

    /// `deleters_at` over rows already read from the index (`Index::deleter_rows`).
    #[allow(clippy::type_complexity)]
    pub(crate) fn removers(
        &self,
        rows: BTreeMap<BlockId, Vec<(Hash, Option<(Hash, Location)>)>>,
        head: &Hash,
    ) -> Result<HashMap<BlockId, Hash>, StoreError> {
        let mut out = HashMap::new();
        if rows.values().all(|r| r.iter().all(|(_, at)| at.is_none())) {
            return Ok(out);
        }
        let bound = self
            .index()
            .typed(kinds::LANDING, head)?
            .ok_or(StoreError::NotFound(*head))?;
        // the states of the landings read, by landing (None: before any landing)
        let mut states: HashMap<Option<Hash>, StateSnapshot> = HashMap::new();
        for (block, rows) in rows {
            // the landings that carried a delete of `block`, latest first, each with its deletes
            let mut landings: BTreeMap<Reverse<Location>, (Hash, Vec<Hash>)> = BTreeMap::new();
            for (c, at) in rows {
                if let Some((l, loc)) = at
                    && loc <= bound
                {
                    landings
                        .entry(Reverse(loc))
                        .or_insert((l, vec![]))
                        .1
                        .push(c);
                }
            }
            for (l, deletes) in landings.into_values() {
                let rec = self.landing(&l)?;
                let gone = !self
                    .state_cached(&mut states, Some(l))?
                    .blocks
                    .contains_key(&block);
                if gone
                    && self
                        .state_cached(&mut states, rec.prev)?
                        .blocks
                        .contains_key(&block)
                {
                    // a replayed delete and its source are both rows of the replay's landing
                    let mut best: Option<(bool, Hash)> = None;
                    for c in deletes {
                        let key = (!self.index().carries(&l, &c)?, c);
                        best = Some(best.map_or(key, |k| k.min(key)));
                    }
                    out.insert(block, best.expect("one delete at least").1);
                    break;
                }
            }
        }
        Ok(out)
    }

    fn state_cached<'s>(
        &self,
        states: &'s mut HashMap<Option<Hash>, StateSnapshot>,
        landing: Option<Hash>,
    ) -> Result<&'s StateSnapshot, StoreError> {
        if let std::collections::hash_map::Entry::Vacant(e) = states.entry(landing) {
            e.insert(self.state_of(landing)?);
        }
        Ok(&states[&landing])
    }

    /// Of `changes` (producers of one version), the one that last wrote it as of landing `head`:
    /// the one whose landing was written last at or before `head` (of one landing's, the one
    /// written last), or, when none had landed by then (or there is no `head`), the one written
    /// first. A block written back to an earlier text has that text's version again; blame
    /// names the change that wrote it last, where `producer` names the one canon first got it
    /// from.
    pub fn producer_at(
        &self,
        changes: &[Hash],
        head: Option<&Hash>,
    ) -> Result<Option<Hash>, StoreError> {
        if changes.len() <= 1 {
            return Ok(changes.first().copied());
        }
        let at = |kind: u8, h: &Hash| -> Result<Location, StoreError> {
            self.index().typed(kind, h)?.ok_or(StoreError::NotFound(*h))
        };
        if let Some(head) = head {
            let bound = at(kinds::LANDING, head)?;
            let mut landed: Option<(Location, Location, Hash)> = None;
            for c in changes {
                if let Some(l) = self.index().first_carrier(c, None)? {
                    let l = at(kinds::LANDING, &l)?;
                    if l <= bound {
                        let key = (l, at(kinds::CHANGE, c)?, *c);
                        landed = Some(landed.map_or(key, |k| k.max(key)));
                    }
                }
            }
            if let Some((_, _, c)) = landed {
                return Ok(Some(c));
            }
        }
        let mut first: Option<(Location, Hash)> = None;
        for c in changes {
            let key = (at(kinds::CHANGE, c)?, *c);
            first = Some(first.map_or(key, |k| k.min(key)));
        }
        Ok(first.map(|(_, c)| c))
    }

    /// Of `changes` (producers of one version), the one that last wrote it before `change` did:
    /// of those landed before `change`'s landing, or in that landing and written before
    /// `change`, the one whose landing and then itself was written last. Unlike
    /// [`Self::producer_at`] it names one occurrence of a version that a block took more than
    /// once: the one `change` read as its base. None when `change` has not landed or none of
    /// `changes` landed before it.
    pub fn producer_before(
        &self,
        changes: &[Hash],
        change: &Hash,
    ) -> Result<Option<Hash>, StoreError> {
        let at = |kind: u8, h: &Hash| -> Result<Location, StoreError> {
            self.index().typed(kind, h)?.ok_or(StoreError::NotFound(*h))
        };
        let Some(own) = self.index().first_carrier(change, None)? else {
            return Ok(None);
        };
        let bound = (at(kinds::LANDING, &own)?, at(kinds::CHANGE, change)?);
        let mut last: Option<(Location, Location, Hash)> = None;
        for c in changes {
            if let Some(l) = self.index().first_carrier(c, None)? {
                let key = (at(kinds::LANDING, &l)?, at(kinds::CHANGE, c)?, *c);
                if (key.0, key.1) < bound {
                    last = Some(last.map_or(key, |k| k.max(key)));
                }
            }
        }
        Ok(last.map(|(_, _, c)| c))
    }

    /// Of `changes`, the one written last.
    pub fn written_last(&self, changes: &[Hash]) -> Result<Option<Hash>, StoreError> {
        if changes.len() <= 1 {
            return Ok(changes.first().copied());
        }
        let mut last: Option<(Location, Hash)> = None;
        for c in changes {
            let loc = self
                .index()
                .typed(kinds::CHANGE, c)?
                .ok_or(StoreError::NotFound(*c))?;
            let key = (loc, *c);
            last = Some(last.map_or(key, |k| k.max(key)));
        }
        Ok(last.map(|(_, c)| c))
    }

    /// The changes with an op that produces `version`, ascending.
    pub fn producers(&self, version: &Hash) -> Result<Vec<Hash>, StoreError> {
        self.index().producers(version)
    }

    /// Calls `f` with the hash of every stored object of `kind` (every BLOCK version, whether a
    /// change produced it or not), once each, in ascending hash order, from the index (no log
    /// walk).
    pub fn for_each_object_of(
        &self,
        kind: u8,
        f: impl FnMut(Hash) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.shared.kind_walks.fetch_add(1, Ordering::Relaxed);
        self.index().for_each_object_of(kind, f)
    }

    /// [`StoreReader::for_each_object_of`] for the objects of `kind` whose hash's lower-case hex
    /// starts with `hex`, from a range of the index (no walk of every object).
    pub fn for_each_object_of_with_prefix(
        &self,
        kind: u8,
        hex: &str,
        f: impl FnMut(Hash) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.index().for_each_object_of_with_prefix(kind, hex, f)
    }

    /// The changes with an op that deletes `block`, ascending.
    pub fn deleters(&self, block: &BlockId) -> Result<Vec<Hash>, StoreError> {
        self.index().deleters(block)
    }

    /// The TRANSITION record with hash `h` (plan M2e2, D-Z0EMP).
    pub fn transitions(&self, h: &Hash) -> Result<Transitions, StoreError> {
        self.get_typed(kinds::TRANSITION, h)
    }

    /// The open tensions the logged moves fold to: (id, the hash of the record that opened it),
    /// in id order.
    pub fn open_tensions(&self) -> Result<Vec<(Hash, Hash)>, StoreError> {
        self.index().open_tensions()
    }

    /// The open suspects the logged moves fold to: (suspect key, the hash of the record that
    /// made it new), in key order.
    pub fn open_suspects(&self) -> Result<Vec<(Hash, Hash)>, StoreError> {
        self.index().open_suspects()
    }
}

impl Store {
    /// How a change is laid out in a write, the one definition every change-writing path uses:
    /// sets `change.deps` (see `change_deps`; `view` is the view it is committed to, if any), then
    /// returns the `BLOCK` frames of its creates and updates followed by
    /// the `CHANGE` frame, and the position of that `CHANGE` frame. The change's id is
    /// `Hash::of(&items[change_pos].1)`.
    pub(crate) fn change_frames(
        &self,
        change: &mut Change,
        view: Option<&str>,
        conflicts: &[Conflict],
    ) -> Result<(Frames, usize), StoreError> {
        // a read projection is never serialized as an original object
        self.refuse_projection(change)?;
        // a stored read is checked against its bytes before this edit of its deps, then becomes
        // a new change: the commit writes it in the latest encoding
        if change.stored_identity().is_some() {
            crate::codec::encode(kinds::CHANGE, &*change)?;
            change.read_identity = None;
        }
        change.deps = self.change_deps_resolving(change, view, conflicts)?;
        let mut items = vec![];
        for op in &change.ops {
            if let Op::Create { block } | Op::Update { block, .. } = op {
                items.push(crate::codec::item_new(kinds::BLOCK, block));
            }
        }
        items.push(crate::codec::item(kinds::CHANGE, change)?);
        let change_pos = items.len() - 1;
        Ok((items, change_pos))
    }

    pub(crate) fn ref_items_pub(&self, refs: Vec<(String, Vec<u8>)>) -> Vec<(u8, Vec<u8>)> {
        self.ref_items(refs)
    }
}

impl StoreReader {
    /// The bytes the store's capped map cache holds (charged against its budget,
    /// [`crate::snapshot::MAP_CACHE_BYTES`]). The deep-gate memory soak subtracts it from the
    /// daemon's live memory.
    pub fn map_cache_bytes(&self) -> usize {
        self.shared.maps.stats().1
    }

    /// QA only: shows `f` the maps the capped map cache keeps.
    #[cfg(feature = "qa-memory-census")]
    pub fn visit_cached_maps(&self, f: &mut crate::snapshot::CachedMaps<'_>) {
        self.shared.maps.visit(f);
    }

    /// QA only: calls `f` with each view name whose included set the readers keep and that
    /// set, and returns the capacity of the table that holds them. No name becomes more
    /// recently read.
    #[cfg(feature = "qa-memory-census")]
    pub fn visit_included_sets(&self, f: &mut dyn FnMut(&String, &Arc<Vec<Hash>>)) -> usize {
        let sets = self.shared.sets.lock().unwrap_or_else(|e| e.into_inner());
        for (name, ((_, set), _)) in &sets.by_name {
            f(name, set);
        }
        sets.by_name.capacity()
    }

    /// The bytes the index database's page cache holds, as redb's counters measure them: kept
    /// within [`crate::index::INDEX_CACHE_BYTES`], and never less than its pages take
    /// (`Index::cache_bytes`).
    pub fn index_cache_bytes(&self) -> usize {
        self.index().cache_bytes()
    }

    /// The bytes the store's capped caches hold: the map cache ([`StoreReader::map_cache_bytes`])
    /// and the index database's page cache ([`StoreReader::index_cache_bytes`]). The deep-gate
    /// memory soak subtracts it from the daemon's live memory.
    pub fn capped_cache_bytes(&self) -> usize {
        self.map_cache_bytes() + self.index_cache_bytes()
    }

    /// The deps the store gives `change` when it commits it to `view` (or, with no view, through
    /// `commit_change`), sorted ascending and deduplicated:
    /// - for each op's base, its producers that `view` includes; when it includes none (the base
    ///   came from canon), or there is no view, `producer(base)`. A version two views wrote
    ///   identically has a producer in each, and a dep must name the writer's own. An included
    ///   producer is left out when it landed only through a replay, at or before the view's
    ///   `effective_base`. No landing carries it, so a dep must not name it. A merge of the view
    ///   leaves it out (`leave_out_sources`);
    /// - for each id one of its ops creates: when committed to `view`, every change `view`
    ///   includes that deletes it (so a delete and a re-create under one id merge in that
    ///   order). A delete that landed only through a replay is left out in the same way;
    /// - for each such id, also the delete that removed it from canon as of the landing the
    ///   writer read (`effective_base`, canon's head with no view; see `deleters_at`), as the
    ///   writer saw the id deleted there. A re-create that does not depend on the delete that
    ///   removed the id from its merge base conflicts with it in the merge.
    pub fn change_deps(
        &self,
        change: &Change,
        view: Option<&str>,
    ) -> Result<Vec<Hash>, StoreError> {
        self.change_deps_resolving(change, view, &[])
    }

    /// `change_deps`, plus, for each op whose block has a conflict in `conflicts`, the change of
    /// every side that has one: a write under a recorded conflict depends on every side, so the
    /// merge reads it as the conflict's resolution (res1). The merge leaves a source that is
    /// already in the view's base out (`leave_out_sources`), so it is no side there.
    pub fn change_deps_resolving(
        &self,
        change: &Change,
        view: Option<&str>,
        conflicts: &[Conflict],
    ) -> Result<Vec<Hash>, StoreError> {
        let mut deps = BTreeSet::new();
        // `view`'s included set, read once and only when a dep needs it
        let mut included: Option<HashSet<Hash>> = None;
        for op in &change.ops {
            match op {
                Op::Create { .. } => {}
                Op::Update { base, .. } | Op::Delete { base, .. } => {
                    let producers = self.index().producers(base)?;
                    if producers.is_empty() {
                        // a version of the captured frontier's map, written behind the
                        // frontier of an incomplete history (D-4PV25): its producer is not
                        // held, so no dep can name it; the merge settles such a base side
                        if self.frontier_map_holds(op.block_id(), base)? {
                            continue;
                        }
                        return Err(StoreError::NotFound(*base));
                    }
                    if producers.len() > 1
                        && let Some(view) = view
                    {
                        let included = self.included_set(&mut included, view)?;
                        let base = self.effective_base(view)?;
                        let mut own = vec![];
                        for p in producers.into_iter().filter(|p| included.contains(p)) {
                            if !self.landed_by_replay(&p, base.as_ref())? {
                                own.push(p);
                            }
                        }
                        if !own.is_empty() {
                            deps.extend(own);
                            continue;
                        }
                    }
                    deps.insert(self.producer(base)?.ok_or(StoreError::NotFound(*base))?);
                }
            }
        }
        // the creates: one index read for all their ids, and more only for an id once deleted
        let rows = self
            .index()
            .deleter_rows(change.ops.iter().filter_map(|op| match op {
                Op::Create { block } => Some(&block.id),
                _ => None,
            }))?;
        if !rows.is_empty() {
            let base = match view {
                Some(view) => {
                    let included = self.included_set(&mut included, view)?;
                    let base = self.effective_base(view)?;
                    for (d, _) in rows.values().flatten() {
                        if included.contains(d) && !self.landed_by_replay(d, base.as_ref())? {
                            deps.insert(*d);
                        }
                    }
                    base
                }
                None => self.canon_head()?,
            };
            if let Some(base) = base {
                deps.extend(self.removers(rows, &base)?.into_values());
            }
        }
        for op in &change.ops {
            if let Some(c) = conflicts.iter().find(|c| c.block == *op.block_id()) {
                deps.extend(c.sides.iter().filter_map(|s| s.change));
            }
        }
        Ok(deps.into_iter().collect())
    }

    /// Whether `version` is `id`'s version in the map of an incomplete history's frontier: a
    /// version the store holds with no producer, as the captured canon state proves it. False
    /// with no incomplete history.
    pub fn frontier_map_holds(&self, id: &BlockId, version: &Hash) -> Result<bool, StoreError> {
        let Some(frontier) = self.history_frontier()? else {
            return Ok(false);
        };
        Ok(self.snapshot_at(&frontier)?.blocks.get(id) == Some(version))
    }

    /// The landing view `view` reads from: canon's head for a view with no head or one that
    /// floats (unpinned, nothing included; its next commit catches it up to canon), else its
    /// stored base.
    pub fn effective_base(&self, view: &str) -> Result<Option<Hash>, StoreError> {
        match self.view_head(view)? {
            Some(h) if h.pinned || h.len > 0 => Ok(h.base),
            _ => self.canon_head(),
        }
    }

    /// Whether `change` landed at or before landing `base` only through a replay: the landing
    /// it reads landed at does not carry it itself (D-NME32).
    pub(crate) fn landed_by_replay(
        &self,
        change: &Hash,
        base: Option<&Hash>,
    ) -> Result<bool, StoreError> {
        let (Some(base), Some(l)) = (base, self.index().landing_of(change)?) else {
            return Ok(false);
        };
        if self.index().carries(&l, change)? {
            return Ok(false);
        }
        let at = |h: &Hash| -> Result<Location, StoreError> {
            self.index()
                .typed(kinds::LANDING, h)?
                .ok_or(StoreError::NotFound(*h))
        };
        Ok(at(&l)? <= at(base)?)
    }

    fn included_set<'a>(
        &self,
        slot: &'a mut Option<HashSet<Hash>>,
        view: &str,
    ) -> Result<&'a HashSet<Hash>, StoreError> {
        if slot.is_none() {
            *slot = Some(self.included(view)?.iter().copied().collect());
        }
        Ok(slot.as_ref().expect("set above"))
    }
}

impl StoreReader {
    /// `RedactionPending` once a removal failed after its apply was synced: no reader of this
    /// store family serves content again.
    pub(crate) fn refuse_pending(&self) -> Result<(), StoreError> {
        if self.shared.pending.load(Ordering::Acquire) {
            return Err(StoreError::RedactionPending);
        }
        Ok(())
    }
}

/// A frame check captured by [`Store::capture_frame_check`]: it holds no store handle, so it
/// may move to another thread.
pub struct FrameCheck {
    reader: StoreReader,
    upto: Location,
    auth: Arc<crate::redaction_io::Authorization>,
}

impl FrameCheck {
    /// [`Store::verify_report`] of the log as it stood at the capture: every frame before the
    /// captured end read whole and its hash checked, an authorized hole by its header alone,
    /// each batch marker matched against its batch, and a sealed segment that does not end at a
    /// marker refused; the counts are `verify_report`'s. A batch sealed after the capture is not
    /// read: the caller compares what it captured again before it acts on the result.
    pub fn run(self) -> Result<VerifyReport, StoreError> {
        self.reader.refuse_pending()?;
        let (frames, holes) = self
            .reader
            .segments()
            .verify_frames_upto(self.upto, &self.auth.holes)?;
        let redaction = self.auth.is_active().then(|| RedactionCounts {
            checked_payloads: (frames - holes) as u64,
            ..self.auth.counts()
        });
        Ok(VerifyReport { frames, redaction })
    }
}

/// The removal of payloads (`crate::redaction_io`): finishing authorized work, the live apply
/// writer, and fsck's counts.
impl Store {
    /// The error of a write on a poisoned store: `RedactionPending` after a removal failed past
    /// its synced apply, else the poisoned-handle error.
    fn poisoned_err(&self) -> StoreError {
        if self.shared.pending.load(Ordering::Acquire) {
            StoreError::RedactionPending
        } else {
            poisoned_error()
        }
    }

    /// A failure after a synced apply: the handle is poisoned for writes and reads, its index
    /// is not checkpointed (the close removes it and the next open rebuilds it from the log), and
    /// the error is `RedactionPending`. Nothing is rolled back: the apply stays in the log, and
    /// the next open finishes the exact authorized operation.
    fn pending_failure(&mut self) -> StoreError {
        self.poison();
        self.shared.pending.store(true, Ordering::Release);
        self.stale_index = true;
        StoreError::RedactionPending
    }

    /// Advances the store family's redaction epoch to `epoch` (one past the current value; the
    /// caller checked it) after an apply batch is synced and before any payload is written. The
    /// store's own reader takes the new epoch; every reader taken before keeps its old one, and
    /// refuses new responses with `RedactedState`.
    fn advance_epoch(&mut self, epoch: u64) {
        self.shared.epoch.store(epoch, Ordering::Release);
        self.shared.maps.clear();
        if let Some(r) = self.reader.as_mut() {
            r.epoch = epoch;
        }
    }

    /// Abandons the open held batch without sealing it, as a failed seal does: the log is cut
    /// back to the batch's start, nothing of the batch is acknowledged, and nothing it holds is
    /// authorized (no marker and no sync were written, so no redaction apply in it takes effect
    /// and the epoch does not move). The index already holds entries of the abandoned frames, so
    /// the store is poisoned until reopen; the close removes the index and the next open
    /// rebuilds it from the log. Does nothing when no batch is open.
    ///
    /// The engine calls it when a batch that holds a redaction apply cannot be sealed with the
    /// moves it computed (a preview or move failure before authorization), and when an import
    /// fails before its seal. Returns what became of the batch: [`Rollback::NothingOpen`],
    /// [`Rollback::Confirmed`] (the log is cut back), or [`Rollback::Unproven`] (the cut
    /// failed: the batch's unmarked frames may stay in the log until the next open sets them
    /// aside).
    pub fn abandon_open_batch(&mut self) -> Rollback {
        let Some(open) = self.open.take() else {
            return Rollback::NothingOpen;
        };
        let ahead = self.held_features.take().is_some();
        self.poison();
        self.stale_index = true;
        if self.roll_back(open.start) {
            if ahead {
                self.restore_mirror();
            }
            Rollback::Confirmed
        } else {
            Rollback::Unproven
        }
    }

    /// The rollback of a failed batch: the log is cut back to `to`. Returns whether it was; a
    /// rollback that fails poisons the store. Only after a confirmed rollback may a caller put
    /// `FORMAT` back ([`Store::restore_mirror`]): a batch that stays in the log, marked, uses
    /// the features `FORMAT` lists.
    fn roll_back(&mut self, to: Location) -> bool {
        let rolled_back =
            !std::mem::take(&mut self.faults.rollback) && self.log.truncate_to(to).is_ok();
        if !rolled_back {
            self.poison();
        }
        self.last_rollback = Some(rolled_back);
        rolled_back
    }

    /// Whether the index's seven redaction tables hold exactly the rows the log's validated records
    /// before `upto` (the index's `indexed_upto`) give. They are derived again, in an index in
    /// memory, from the requests, the validated applies and the validated carried records;
    /// nothing in the index is trusted. Only a log with none of these and an index with no row
    /// skips the derivation.
    fn redaction_index_matches(&self, upto: Location) -> Result<bool, StoreError> {
        let auth = Arc::clone(self.log.authorization());
        let have = self.index().redaction_rows()?;
        if auth.requests.is_empty()
            && auth.applies.is_empty()
            && auth.carried.is_empty()
            && have.iter().all(|t| t.is_empty())
        {
            return Ok(true);
        }
        let want = Index::in_memory()?;
        let entries = auth.index_entries(self.log.readers(), upto)?;
        want.apply(&entries, upto)?;
        Ok(want.redaction_rows()? == have)
    }

    /// Makes the index's redaction rows the ones the log's validated records before `upto` give:
    /// on any difference the index is rebuilt from the log and checked again. Returns whether it
    /// was rebuilt. A difference that remains after the rebuild is corruption
    /// (`RedactionCorrupt` at the redaction record the authorization does not hold), never a
    /// silent rebuild at every open.
    fn ensure_redaction_index(&mut self, upto: Location) -> Result<bool, StoreError> {
        if self.redaction_index_matches(upto)? {
            return Ok(false);
        }
        self.reindex_with(false)?;
        let upto = self.index().indexed_upto()?;
        if !self.redaction_index_matches(upto)? {
            return Err(self.unexplained_redaction_rows());
        }
        Ok(true)
    }

    /// The refusal of redaction rows a rebuilt index still holds and the log's authorization
    /// does not give: `RedactionCorrupt` at the first redaction request, apply or carried record
    /// frame of the log that the authorization does not hold (else at its first record, or the
    /// log's start).
    fn unexplained_redaction_rows(&self) -> StoreError {
        let auth = Arc::clone(self.log.authorization());
        let walked = self.log.for_each_view(ORIGIN, |loc, v, _| {
            let held = match v.kind {
                kinds::REDACTION => auth
                    .requests
                    .binary_search_by_key(&loc, |(l, _)| *l)
                    .is_ok(),
                kinds::REDACTION_APPLY => auth.holds_apply(loc),
                kinds::REDACTION_CARRIED => auth.holds_carried(loc),
                _ => true,
            };
            if held {
                Ok(())
            } else {
                Err(StoreError::corrupt_at(loc))
            }
        });
        match walked {
            Err(e) => e,
            Ok(()) => {
                let first = auth
                    .requests
                    .first()
                    .map(|(l, _)| *l)
                    .into_iter()
                    .chain(auth.applies.first().map(|a| a.loc))
                    .chain(auth.carried.first().map(|c| c.at))
                    .min()
                    .unwrap_or(ORIGIN);
                StoreError::corrupt_at(first)
            }
        }
    }

    /// Finishes the removal an open found authorized, before the open returns. A failure is
    /// `RedactionPending` (the open is refused; the next one retries), except a proof the open
    /// finds broken, which stays `RedactionCorrupt`.
    fn finish_redactions_at_open(&mut self) -> Result<(), StoreError> {
        if self.log.authorization().holes.is_empty() {
            return Ok(());
        }
        match self.finish(true) {
            Ok(_) => Ok(()),
            Err(e @ (StoreError::RedactionCorrupt { .. } | StoreError::DedupCorrupt)) => Err(e),
            Err(_) => Err(StoreError::RedactionPending),
        }
    }

    /// Finishes every authorized removal this store's log holds: each authorized payload that is
    /// not all zero yet (intact, or partly zeroed by an interrupted removal) is overwritten with
    /// zeros through one fixed buffer, in `(segment, offset)` order; each affected segment is
    /// synced; then the derived index is rebuilt from the surviving data and the residues (no
    /// old index is kept). Work already complete is recognized and left alone, so the call is
    /// safe to repeat. Returns the active redaction's objects, frames and bytes, and the
    /// authorized payloads found intact (and hashed) before this call erased them.
    ///
    /// The open runs it before it returns a store, and the live apply writer runs it after the
    /// apply batch is synced. A failure poisons the store (`RedactionPending`): no write and no
    /// read is served, and the next open finishes the removal.
    pub fn finish_redactions(&mut self) -> Result<RedactionCounts, StoreError> {
        self.ensure_writable()?;
        if self.poisoned {
            return Err(self.poisoned_err());
        }
        if self.open.is_some() {
            return Err(batch_open("first"));
        }
        match self.finish(false) {
            Ok(c) => Ok(c),
            Err(e @ (StoreError::RedactionCorrupt { .. } | StoreError::DedupCorrupt)) => Err(e),
            Err(_) => Err(self.pending_failure()),
        }
    }

    /// The work of `finish_redactions`. `at_open`: the open's run, which reaches the
    /// after-apply-sync failpoint before its first zero write (the live writer reaches it right
    /// after its sync).
    fn finish(&mut self, at_open: bool) -> Result<RedactionCounts, StoreError> {
        self.finish_erasing(at_open).map(|(c, _)| c)
    }

    /// `finish`, and whether it erased anything (and so rebuilt the index).
    fn finish_erasing(&mut self, at_open: bool) -> Result<(RedactionCounts, bool), StoreError> {
        let auth = Arc::clone(self.log.authorization());
        // D-1ER84: every mapped copy of a removed source is a target the same authority removes
        // (a block's mapped change embeds that exact version); anything else is map damage,
        // refused before a byte is erased, so no mapped copy can bring the text back
        {
            let map = self.log.spans().read().unwrap_or_else(|e| e.into_inner());
            for loc in auth.holes.keys() {
                if map
                    .dependents_of(loc)
                    .iter()
                    .any(|t| !auth.holes.contains_key(t))
                {
                    return Err(StoreError::DedupCorrupt);
                }
            }
        }
        let mut counts = auth.counts();
        let mut affected: BTreeSet<u32> = BTreeSet::new();
        for (loc, hole) in &auth.holes {
            let state = self.log.hole_state(*loc, hole)?;
            if !auth.erasable(loc) {
                // a span only a carried record explains is never erased: the bootstrap found it
                // all zero, and anything else now is damage
                if state != Some(true) {
                    return Err(StoreError::corrupt_at(*loc));
                }
                continue;
            }
            match state {
                Some(true) => continue,
                Some(false) => counts.checked_payloads += 1,
                None => {}
            }
            if at_open && affected.is_empty() {
                crate::redaction_io::hit(crate::redaction_io::Failpoint::AfterApplySync)?;
            }
            // D-CRXNA: an upgrade backup holds the text too. Each goes before the first zero
            // write, so a kill in between leaves payloads that the next open zeroes, and it then
            // erases any backup again
            if affected.is_empty() {
                self.erase_upgrade_backups()?;
            }
            let span = crate::redaction_io::drop_span(*loc, hole, &auth.spans[loc]);
            self.log.zero_payload(&span)?;
            affected.insert(loc.segment);
        }
        if affected.is_empty() {
            return Ok((counts, false));
        }
        self.log.sync_segments(&affected)?;
        crate::redaction_io::hit(crate::redaction_io::Failpoint::AfterSegmentSync)?;
        self.reindex_after_removal()?;
        Ok((counts, true))
    }

    /// A removal's erase of the store's upgrade backups (D-CRXNA,
    /// `crate::upgrade::erase_backups`): all but the backup of a sealed upgrade whose completion
    /// is pending, which the last receipt names.
    fn erase_upgrade_backups(&self) -> Result<(), StoreError> {
        let pending = if self.completion_pending {
            let receipt = self
                .index()
                .get_ref(format::REF_UPGRADE)?
                .map(|v| format::UpgradeReceipt::parse(&v))
                .transpose()
                .map_err(|e| {
                    StoreError::Decode(format!("meta/upgrade is not a valid receipt: {e}"))
                })?;
            receipt.map(|r| r.backup)
        } else {
            None
        };
        crate::upgrade::erase_backups(&self.dir, pending.as_deref())
    }

    /// Reads and hash-checks every frame as `verify` does, reading the authorized holes as frames
    /// whose payloads are neither read nor hashed, and returns the data frames with, when an
    /// active redaction exists, its counts (`checked_payloads`: the intact data frames hashed).
    pub fn verify_report(&self) -> Result<VerifyReport, StoreError> {
        if self.open.is_some() {
            return Err(batch_open("first"));
        }
        let (frames, holes) = self.log.verify_frames_counted()?;
        let auth = self.log.authorization();
        let redaction = auth.is_active().then(|| RedactionCounts {
            checked_payloads: (frames - holes) as u64,
            ..auth.counts()
        });
        Ok(VerifyReport { frames, redaction })
    }

    /// [`Store::verify_report`]'s capture, for a check that runs off the writer (a history
    /// completion's full check on a daemon's blocking pool): a reader, the log's end and its
    /// authorization as they stand now. [`FrameCheck::run`] then reads every frame up to that
    /// end with no store handle. An open batch is refused, as `verify_report` refuses it.
    pub fn capture_frame_check(&self) -> Result<FrameCheck, StoreError> {
        if self.open.is_some() {
            return Err(batch_open("first"));
        }
        Ok(FrameCheck {
            reader: self.reader(),
            upto: self.log.end(),
            auth: Arc::clone(self.log.authorization()),
        })
    }

    /// Seals one batch that holds REDACTION_APPLY records, then finishes the removal before it
    /// returns. Kept apart from the ordinary append path:
    ///
    /// 1. Before anything is written, the batch is validated with the log as the open validates
    ///    it (`redaction_io::bootstrap_pending`): a landing no person approved is
    ///    `RedactionHuman`, any other failure `RedactionCorrupt`; the epoch's next value is
    ///    checked (overflow is `RedactionPending`).
    /// 2. The batch is appended with its marker and synced. A failure up to here rolls back as
    ///    an ordinary write does: nothing is acknowledged.
    /// 3. From the sync on the removal is authorized and irreversible: the store family's epoch
    ///    advances once (older readers refuse new responses with `RedactedState`), the batch is
    ///    indexed, and `finish_redactions` erases, syncs and rebuilds the index. A failure here
    ///    never truncates the batch: it poisons the handle (`RedactionPending`) and the next open
    ///    finishes the removal.
    pub(crate) fn seal_apply_batch(
        &mut self,
        items: Vec<(u8, Vec<u8>)>,
    ) -> Result<RedactionCounts, StoreError> {
        self.ensure_writable()?;
        if self.poisoned {
            return Err(self.poisoned_err());
        }
        if self.open.is_some() {
            return Err(batch_open("before a redaction apply"));
        }
        if !items
            .iter()
            .any(|(k, _)| crate::codec::logical_kind(*k) == kinds::REDACTION_APPLY)
        {
            return Err(StoreError::Refused(
                "a redaction apply batch holds at least one REDACTION_APPLY".into(),
            ));
        }
        crate::redaction_io::refuse_oversized_records(&items)?;
        self.check_refs(&items, RefWrite::Public)?;
        self.refuse_removed(&items)?;
        self.check_new_signatures(&items)?;
        let (_, batch) = self.dedupe(items)?;
        let start = self.log.batch_start(&batch);
        let auth = crate::redaction_io::bootstrap_pending(self.log.readers(), start, &batch)?;
        let epoch = self
            .shared
            .epoch
            .load(Ordering::Acquire)
            .checked_add(1)
            .ok_or(StoreError::RedactionPending)?;
        let mut probe = Resolver::new(&NoneHeld);
        for (kind, payload) in &batch {
            entries_for_frame(*kind, Hash::of(payload), ORIGIN, payload, &mut probe)?;
        }
        self.check_bound()?;
        let before = self.log.end();
        let placed = match self.log.append_batch(&batch) {
            Ok(p) => p,
            Err(e) => {
                self.roll_back(before);
                return Err(e.into());
            }
        };
        let placed_entries = match self.placed_entries_under(&batch, &placed, &auth) {
            Ok(e) => e,
            Err(e) => {
                self.roll_back(before);
                return Err(e);
            }
        };
        self.log.crash_point(CrashPoint::BeforeSync);
        if let Err(e) = self.log.sync() {
            self.roll_back(before);
            return Err(e.into());
        }
        // authorized: the apply is durable, and no error below rolls it back
        self.log.set_authorization(Arc::new(auth));
        if crate::redaction_io::hit(crate::redaction_io::Failpoint::AfterApplySync).is_err() {
            return Err(self.pending_failure());
        }
        self.advance_epoch(epoch);
        if self.take_index_fault() || self.index().apply(&placed_entries, self.log.end()).is_err() {
            return Err(self.pending_failure());
        }
        self.writes += 1;
        self.acknowledge(
            batch
                .iter()
                .zip(&placed)
                .map(|((kind, _), (_, hash))| (*kind, *hash))
                .collect(),
        );
        match self.finish(false) {
            Ok(c) => Ok(c),
            Err(_) => Err(self.pending_failure()),
        }
    }

    /// The seal hook of a held batch that holds REDACTION_APPLY records. `last` must be empty or
    /// the one final TRANSITION; anything else is `Refused`. Then the batch (its frames read
    /// back from the log, then `last`) is validated as the open validates a stored one. Both
    /// checks run before anything more is written; a refusal leaves the batch open and nothing
    /// poisoned. Then `last` and the marker are appended and synced; a failure there truncates
    /// the batch and poisons the store, as `seal` does. From the sync on, the removal is
    /// authorized: the epoch advances once, the batch's apply masks (which `append_held` kept
    /// out of the shared index) and `last` are indexed, and `finish_redactions` runs; a failure
    /// poisons the handle with `RedactionPending` and never truncates the batch.
    fn seal_held_apply(&mut self, last: Vec<(u8, Vec<u8>)>) -> Result<RedactionCounts, StoreError> {
        // `land_atomic` checked the applies against the log as it stood then, and their masks
        // are not active yet: a BLOCK, CHANGE or BLOB_CHUNK in the tail could add a copy of the
        // removed content that no span covers. So the tail holds the TRANSITION only.
        if !(last.is_empty()
            || (last.len() == 1 && crate::codec::logical_kind(last[0].0) == kinds::TRANSITION))
        {
            return Err(StoreError::Refused(
                "a held batch that holds a redaction apply seals with nothing or one TRANSITION"
                    .into(),
            ));
        }
        let start = self.open.as_ref().expect("a batch is open").start;
        let mut batch: Vec<(u8, Vec<u8>)> = vec![];
        // the masks of the batch's applies, which `append_held` left out of the shared index
        let mut activation: Vec<IndexEntry> = vec![];
        self.log
            .for_each_from(start, |loc, kind, hash, payload, _| {
                if kind == kinds::REDACTION_APPLY {
                    activation.push(crate::redaction::apply_entry(hash, loc, payload)?);
                }
                batch.push((kind, payload.to_vec()));
                Ok::<(), StoreError>(())
            })?;
        batch.extend(last.iter().cloned());
        crate::redaction_io::refuse_oversized_records(&batch)?;
        let auth = crate::redaction_io::bootstrap_pending(self.log.readers(), start, &batch)?;
        let epoch = self
            .shared
            .epoch
            .load(Ordering::Acquire)
            .checked_add(1)
            .ok_or(StoreError::RedactionPending)?;
        let mut probe = Resolver::new(&NoneHeld);
        for (kind, payload) in &last {
            entries_for_frame(*kind, Hash::of(payload), ORIGIN, payload, &mut probe)?;
        }
        let synced = (|| -> Result<Vec<IndexEntry>, StoreError> {
            let placed = self.log.append_frames(&last, false)?;
            let open = self.open.as_mut().expect("a batch is open");
            open.frames.extend(
                last.iter()
                    .zip(&placed)
                    .map(|((k, _), (_, h))| (crate::codec::logical_kind(*k), *h)),
            );
            let placed_entries = self.placed_entries(&last, &placed)?;
            let open = self.open.as_ref().expect("a batch is open");
            self.log
                .append_marker(open.start, open.frames.iter().map(|(_, h)| h))?;
            self.log.crash_point(CrashPoint::BeforeSync);
            self.log.sync()?;
            Ok(placed_entries)
        })();
        let placed_entries = match synced {
            Ok(e) => {
                activation.extend(e);
                activation
            }
            Err(e) => {
                // not synced: nothing is authorized, and the batch goes as a failed seal's does.
                // FORMAT goes back to the sealed log's only once the batch is gone: a marker
                // written whole may survive a failed sync, and a failed truncate keeps it in the
                // log, so FORMAT keeps the manifest the batch published
                self.open = None;
                self.poison();
                self.stale_index = true;
                let ahead = self.held_features.take().is_some();
                if self.roll_back(start) && ahead {
                    self.restore_mirror();
                }
                return Err(e);
            }
        };
        // authorized: the apply is durable, and no error below rolls it back. The features the
        // batch first used are the store's from here on, whatever fails next
        self.log.set_authorization(Arc::new(auth));
        if let Some(f) = self.held_features.take() {
            self.features = f;
        }
        if crate::redaction_io::hit(crate::redaction_io::Failpoint::AfterApplySync).is_err() {
            self.open = None;
            return Err(self.pending_failure());
        }
        self.advance_epoch(epoch);
        if self.take_index_fault() || self.index().apply(&placed_entries, self.log.end()).is_err() {
            self.open = None;
            return Err(self.pending_failure());
        }
        let open = self.open.take().expect("a batch is open");
        self.acknowledge(open.frames);
        match self.finish(false) {
            Ok(c) => Ok(c),
            Err(_) => Err(self.pending_failure()),
        }
    }

    /// Takes every batch file of one upload into this holder as one sealed batch (hub p-97JVE,
    /// f-NE0Z4; D-BPYN8: closure and tag in one batch). The checks before anything is written
    /// are `crate::take_batch`'s: each file alone, the union over the holder, the root against
    /// `target`, SIG's subject rule, the root's closure, every new removal's portable proof and
    /// every local copy it removes, uncovered embeddings, then `check` (the caller's validation,
    /// once, under this store's lock), then the receiver caps. A refusal writes nothing.
    ///
    /// The batch holds every record the holder lacks, in canonical order (each read again from
    /// its file and checked against what was indexed: changed input is `input changed during
    /// take` and its bytes are rolled back), each approved drop as its original header and zeros,
    /// then the chosen tag's refs, then one marker and one sync. A batch that changes the
    /// holder's removal authorization is checked once more by the holder's own bootstrap before
    /// its sync; from the sync on, it is authorized: the epoch advances for a new apply, every
    /// local copy is erased and the index is rebuilt, and a failure there is `RedactionPending`
    /// (the next open finishes it) and never rolls the batch back. A take with nothing to write
    /// returns the log's end with zero counts and writes no marker.
    pub fn take_batches<E>(
        &mut self,
        files: &[File],
        target: &crate::take_batch::UploadTarget,
        check: impl FnOnce(
            &mut dyn crate::sync_proof::ObjectSource,
            &crate::take_batch::UploadFacts,
        ) -> Result<crate::take_batch::TagChoice, E>,
    ) -> Result<crate::take_batch::BatchTaken, crate::take_batch::TakeError<E>> {
        use crate::take_batch::{Receiver, TakeError};
        self.refuse_follower_write().map_err(TakeError::Store)?;
        crate::take_batch::check_input_bounds(files.len(), target).map_err(TakeError::Stream)?;
        self.ensure_writable().map_err(TakeError::Store)?;
        if self.poisoned {
            return Err(TakeError::Store(self.poisoned_err()));
        }
        if self.held || self.open.is_some() {
            return Err(TakeError::Store(batch_open("before a take")));
        }
        if self.creation.mode != StoreMode::Holder {
            return Err(TakeError::ModeMismatch);
        }
        let repo = self
            .repo_id()?
            .ok_or_else(|| StoreError::Decode("a holder has no meta/repo_id".into()))?;
        let reader = self.reader();
        let auth = Arc::clone(self.log.authorization());
        let plan = crate::take_batch::prepare(
            &Receiver {
                reader: &reader,
                log: self.log.readers(),
                auth: &auth,
                end: self.log.end(),
                repo,
                features: &self.features,
            },
            files,
            target,
            check,
        )?;
        drop(reader);
        let (end, frames) = self.seal_take(files, &plan, RefWrite::Take)?;
        let empty = plan.writes.is_empty() && plan.refs.is_empty();
        Ok(crate::take_batch::BatchTaken {
            new_objects: plan.writes.len() as u64,
            frames,
            redacted_objects: if empty { 0 } else { plan.redacted_objects },
            end,
            tag_hash: plan.tag_hash,
            tag: plan.tag.expect("an upload's root tag"),
            min_rdy_before: plan.min_rdy.0,
            min_rdy_after: plan.min_rdy.1,
        })
    }

    /// The fetch of a canon or view history into a project (D-3RSCW): the take's checks over
    /// the project (`crate::take_batch::prepare_fetch_checked`), then one sealed batch of its own, held
    /// batches on or off, with the new records, the free tag refs with their free relay answer
    /// refs, and the remote's sync state, which activates `sync_state` when it is the first. It moves no canon or view ref. A
    /// holder is `TakeError::ModeMismatch`; an open held batch is refused; a retry of a fetch
    /// already taken writes nothing.
    pub fn take_fetched<E>(
        &mut self,
        files: &[File],
        target: &crate::take_batch::FetchTarget,
        check: impl FnOnce(
            &mut dyn crate::sync_proof::ObjectSource,
            &crate::take_batch::FetchFacts,
        ) -> Result<(), E>,
    ) -> Result<crate::take_batch::FetchTaken, crate::take_batch::TakeError<E>> {
        self.take_fetched_core(files, None, None, target, check)
    }

    /// A project's take of a canon state (D-GGTYA, D-4PV25): the canon state batches `files`
    /// of remote `target.remote` at `target.url`, rooted at the landing `target.root` (purpose
    /// `canon_state`), checked over the project with the closed state link table
    /// (`crate::take_batch::prepare_state_checked`), then one sealed batch of its own with the
    /// state's records, `canon` at the root, the remote's canon state with the root fetched and
    /// applied, the incomplete history ref `history` (`meta/sync/<remote>/history`) and the
    /// first use of `partial_history`, so an rdy without the feature refuses the store before
    /// it reads it. `history` names the stream's repo, the target's URL and root, is not
    /// complete and counts at most 1,000,000 records; the caller checks that count against its
    /// checked key file first. A project with another canon, or with another incomplete
    /// history, is refused; a retry of a take already made writes nothing.
    pub fn take_canon_state<E>(
        &mut self,
        files: &[File],
        target: &crate::take_batch::FetchTarget,
        history: &crate::sync_state::SyncHistory,
        check: impl FnOnce(
            &mut dyn crate::sync_proof::ObjectSource,
            &crate::take_batch::FetchFacts,
        ) -> Result<(), E>,
    ) -> Result<crate::take_batch::FetchTaken, crate::take_batch::TakeError<E>> {
        self.take_fetched_core(files, None, Some(history), target, check)
    }

    /// [`Store::take_canon_state`] of files that a canon state check of this operation already
    /// checked: `checked` holds one checked batch for each file, in file order, as
    /// [`Store::take_fetched_checked`] takes them.
    pub fn take_canon_state_checked<E>(
        &mut self,
        files: &[File],
        checked: &[&crate::sync_stream::CheckedBatch],
        target: &crate::take_batch::FetchTarget,
        history: &crate::sync_state::SyncHistory,
        check: impl FnOnce(
            &mut dyn crate::sync_proof::ObjectSource,
            &crate::take_batch::FetchFacts,
        ) -> Result<(), E>,
    ) -> Result<crate::take_batch::FetchTaken, crate::take_batch::TakeError<E>> {
        self.take_fetched_core(files, Some(checked), Some(history), target, check)
    }

    /// [`Store::take_fetched`] of files that a batch check of this operation already checked:
    /// `checked` holds one checked batch for each file, in file order
    /// ([`crate::sync_stream::CheckedBatch`], made only by a whole batch check). A file is not
    /// checked again: its bytes are read once more, and only the exact bytes its checked batch
    /// checked keep that check's links, features and index link counts (anything else is
    /// `input changed during take`). The union, closure, typed context, snapshot chains,
    /// removal, capacity and fetch checks over the project, the seal's re-read and its
    /// durability are [`Store::take_fetched`]'s. The inputs, outcome and refusals are
    /// [`Store::take_fetched`]'s; a count of checked batches other than the files' is refused.
    pub fn take_fetched_checked<E>(
        &mut self,
        files: &[File],
        checked: &[&crate::sync_stream::CheckedBatch],
        target: &crate::take_batch::FetchTarget,
        check: impl FnOnce(
            &mut dyn crate::sync_proof::ObjectSource,
            &crate::take_batch::FetchFacts,
        ) -> Result<(), E>,
    ) -> Result<crate::take_batch::FetchTaken, crate::take_batch::TakeError<E>> {
        self.take_fetched_core(files, Some(checked), None, target, check)
    }

    /// [`Store::take_fetched`], [`Store::take_fetched_checked`] and the canon state's takes
    /// (with `history`): one prepare core.
    fn take_fetched_core<E>(
        &mut self,
        files: &[File],
        checked: Option<&[&crate::sync_stream::CheckedBatch]>,
        history: Option<&crate::sync_state::SyncHistory>,
        target: &crate::take_batch::FetchTarget,
        check: impl FnOnce(
            &mut dyn crate::sync_proof::ObjectSource,
            &crate::take_batch::FetchFacts,
        ) -> Result<(), E>,
    ) -> Result<crate::take_batch::FetchTaken, crate::take_batch::TakeError<E>> {
        use crate::take_batch::{Receiver, TakeError};
        self.refuse_follower_write().map_err(TakeError::Store)?;
        if files.is_empty() {
            return Err(TakeError::Stream(
                crate::stream_error::StreamError::bad_record(
                    0,
                    0,
                    crate::stream_error::Reason::NoBatchFiles,
                ),
            ));
        }
        if files.len() > crate::sync_stream::MAX_BATCH_FILES {
            return Err(TakeError::Stream(crate::stream_error::StreamError::limit(
                None,
                0,
                crate::sync_stream::LIMIT_BATCH_FILES,
            )));
        }
        self.ensure_writable().map_err(TakeError::Store)?;
        if self.poisoned {
            return Err(TakeError::Store(self.poisoned_err()));
        }
        if self.open.is_some() {
            return Err(TakeError::Store(batch_open("before a fetch")));
        }
        if self.creation.mode != StoreMode::Project {
            return Err(TakeError::ModeMismatch);
        }
        if !crate::sync_state::is_remote(&target.remote) {
            return Err(TakeError::Store(StoreError::Refused(format!(
                "{:?} is not a remote name",
                target.remote
            ))));
        }
        let repo = self
            .repo_id()?
            .ok_or_else(|| StoreError::Decode("the project has no meta/repo_id".into()))?;
        let reader = self.reader();
        if history.is_some() {
            // a canon state opens a project with no canon of its own, once (D-GGTYA)
            let head = reader.canon_head()?;
            if head.is_some_and(|h| h != target.root) {
                return Err(TakeError::Store(StoreError::Refused(
                    "a canon state is taken only into a project with no canon".into(),
                )));
            }
            if let Some(h) = reader.partial_history_named()?
                && (h.0 != target.remote || h.1.frontier != target.root)
            {
                return Err(TakeError::Store(StoreError::Refused(format!(
                    "the project's history from remote {} is still arriving",
                    h.0
                ))));
            }
        }
        let auth = Arc::clone(self.log.authorization());
        let rx = Receiver {
            reader: &reader,
            log: self.log.readers(),
            auth: &auth,
            end: self.log.end(),
            repo,
            features: &self.features,
        };
        let plan = match history {
            Some(h) => {
                crate::take_batch::prepare_state_checked(&rx, files, checked, target, h, check)?
            }
            None => crate::take_batch::prepare_fetch_checked(&rx, files, checked, target, check)?,
        };
        drop(reader);
        // the fetch is one sealed batch of its own (as a move): no held batch is open here
        let held = std::mem::replace(&mut self.held, false);
        let sealed = self.seal_take(files, &plan, RefWrite::Take);
        self.held = held;
        let (end, frames) = sealed?;
        let empty = plan.writes.is_empty() && plan.refs.is_empty();
        Ok(crate::take_batch::FetchTaken {
            new_objects: plan.writes.len() as u64,
            frames,
            end,
            tags_taken: plan.tags_taken,
            tags_kept: plan.tags_kept,
            min_rdy_before: plan.min_rdy.0,
            min_rdy_after: plan.min_rdy.1,
            redacted_objects: if empty { 0 } else { plan.redacted_objects },
            applies: plan.applies,
        })
    }

    /// A holder's take of a pushed canon or view history (D-FNRXT): the take's checks over the
    /// holder (`crate::take_batch::prepare_history`), then one sealed batch with the records the
    /// holder lacks and the drops the pushed removals approve. Each new apply passes its
    /// portable proof, and the holder's own copies of what it approves are erased once the
    /// batch is durable, as an upload's take erases them. A holder change that embeds an
    /// approved version and that no approval covers refuses the take (`UncoveredChange`). No
    /// ref moves: the hub moves canon or a view afterwards ([`Store::move_canon`]). A project
    /// is `TakeError::ModeMismatch`; a retry of a take already made writes nothing.
    pub fn take_history<E>(
        &mut self,
        files: &[File],
        target: &crate::take_batch::HistoryTarget,
    ) -> Result<crate::take_batch::HistoryTaken, crate::take_batch::TakeError<E>> {
        use crate::take_batch::{Receiver, TakeError};
        self.refuse_follower_write().map_err(TakeError::Store)?;
        if files.is_empty() {
            return Err(TakeError::Stream(
                crate::stream_error::StreamError::bad_record(
                    0,
                    0,
                    crate::stream_error::Reason::NoBatchFiles,
                ),
            ));
        }
        if files.len() > crate::sync_stream::MAX_BATCH_FILES {
            return Err(TakeError::Stream(crate::stream_error::StreamError::limit(
                None,
                0,
                crate::sync_stream::LIMIT_BATCH_FILES,
            )));
        }
        self.ensure_writable().map_err(TakeError::Store)?;
        if self.poisoned {
            return Err(TakeError::Store(self.poisoned_err()));
        }
        if self.held || self.open.is_some() {
            return Err(TakeError::Store(batch_open("before a take")));
        }
        if self.creation.mode != StoreMode::Holder {
            return Err(TakeError::ModeMismatch);
        }
        let repo = self
            .repo_id()?
            .ok_or_else(|| StoreError::Decode("a holder has no meta/repo_id".into()))?;
        let reader = self.reader();
        let auth = Arc::clone(self.log.authorization());
        let plan = crate::take_batch::prepare_history(
            &Receiver {
                reader: &reader,
                log: self.log.readers(),
                auth: &auth,
                end: self.log.end(),
                repo,
                features: &self.features,
            },
            files,
            target,
        )?;
        drop(reader);
        let (end, frames) = self.seal_take(files, &plan, RefWrite::Take)?;
        let empty = plan.writes.is_empty() && plan.refs.is_empty();
        Ok(crate::take_batch::HistoryTaken {
            new_objects: plan.writes.len() as u64,
            frames,
            redacted_objects: if empty { 0 } else { plan.redacted_objects },
            applies: plan.applies,
            end,
            min_rdy_before: plan.min_rdy.0,
            min_rdy_after: plan.min_rdy.1,
        })
    }

    /// A fresh fork's take of its source's canon history (D-99CWC): [`Store::take_history`]'s
    /// guards and checks, with the stream's repo `source` and not this store's own. The store
    /// is a holder or a project. One with canon, with any batch after its creating batch, or (a
    /// project) with a tag or a view is refused, so only a fresh fork takes a history of another
    /// repo. The batch writes the records and approved drops and moves no ref. A project's batch
    /// then writes `origins`, its fork origins in the order given (D-HX6BX), after the records:
    /// so its header pass reads the removals it carries as fetched (`crate::redaction_io`). A
    /// holder's origins are its creating batch's, so a holder refuses any. `crate::fork` is its
    /// one caller.
    pub(crate) fn take_fork_history<E>(
        &mut self,
        files: &[File],
        target: &crate::take_batch::HistoryTarget,
        source: RepoId,
        origins: &[crate::meta::Origin],
    ) -> Result<crate::take_batch::HistoryTaken, crate::take_batch::TakeError<E>> {
        use crate::take_batch::{Receiver, TakeError};
        self.refuse_follower_write().map_err(TakeError::Store)?;
        if files.is_empty() {
            return Err(TakeError::Stream(
                crate::stream_error::StreamError::bad_record(
                    0,
                    0,
                    crate::stream_error::Reason::NoBatchFiles,
                ),
            ));
        }
        if files.len() > crate::sync_stream::MAX_BATCH_FILES {
            return Err(TakeError::Stream(crate::stream_error::StreamError::limit(
                None,
                0,
                crate::sync_stream::LIMIT_BATCH_FILES,
            )));
        }
        self.ensure_writable().map_err(TakeError::Store)?;
        if self.poisoned {
            return Err(TakeError::Store(self.poisoned_err()));
        }
        if self.held || self.open.is_some() {
            return Err(TakeError::Store(batch_open("before a take")));
        }
        // a fresh fork only: no canon and nothing after the creating batch; a project also has
        // no tag and no view (A7)
        let fresh = self.log.end() == self.creation.end
            && self.reader().canon_head()?.is_none()
            && (self.creation.mode == StoreMode::Holder
                || (self.count_refs(crate::holder::TAG_REF)? == 0
                    && self.count_refs(crate::hub_canon::VIEW_REF)? == 0));
        if !fresh {
            return Err(TakeError::Store(StoreError::Refused(format!(
                "a fork takes its source's history only into {}",
                match self.creation.mode {
                    StoreMode::Holder => "a new holder",
                    StoreMode::Project => "a new project",
                }
            ))));
        }
        if self.creation.mode == StoreMode::Holder && !origins.is_empty() {
            return Err(TakeError::Store(StoreError::Refused(
                "a holder's fork origins are its creating batch's".into(),
            )));
        }
        let repo = self
            .repo_id()?
            .ok_or_else(|| StoreError::Decode("a holder has no meta/repo_id".into()))?;
        // each origin names a fork of another repo (`check_meta`'s rule, before any write)
        if origins.iter().any(|o| !o.fork || o.repo_id == repo) {
            return Err(TakeError::Store(StoreError::Refused(
                "a fork's origin names a fork of another repo".into(),
            )));
        }
        let reader = self.reader();
        let auth = Arc::clone(self.log.authorization());
        let mut plan = crate::take_batch::prepare_fork_history(
            &Receiver {
                reader: &reader,
                log: self.log.readers(),
                auth: &auth,
                end: self.log.end(),
                repo,
                features: &self.features,
            },
            files,
            target,
            source,
        )?;
        drop(reader);
        // the origins come after every record: a removal's request or apply precedes them
        plan.refs.extend(origins.iter().map(|o| {
            (
                crate::meta::REF_ORIGIN.to_string(),
                crate::meta::encode_origin(o),
            )
        }));
        let (end, frames) = self.seal_take(files, &plan, RefWrite::Take)?;
        let empty = plan.writes.is_empty() && plan.refs.is_empty();
        Ok(crate::take_batch::HistoryTaken {
            new_objects: plan.writes.len() as u64,
            frames,
            redacted_objects: if empty { 0 } else { plan.redacted_objects },
            applies: plan.applies,
            end,
            min_rdy_before: plan.min_rdy.0,
            min_rdy_after: plan.min_rdy.1,
        })
    }

    /// The batch of a canon or view move whose pushed history carries a removal
    /// (`Store::move_canon_with`, D-FNRXT): the take's checks over the holder
    /// (`crate::take_batch::prepare_history`), then one sealed batch of its own, held batches on
    /// or off, with the records the holder lacks, the approved drops, the move's `refs` (which
    /// list `hub_canon` when the holder does not list it yet) and the features ref last. Every
    /// present record of the quarantine (`records`) must be one the take writes or the holder
    /// holds: other input is `input changed during take`. A failure writes nothing.
    pub(crate) fn take_history_move<E>(
        &mut self,
        files: &[File],
        target: &crate::take_batch::HistoryTarget,
        records: &[(u8, Vec<u8>)],
        refs: Vec<(String, Vec<u8>)>,
    ) -> Result<(), crate::take_batch::TakeError<E>> {
        use crate::take_batch::{Receiver, TakeError};
        self.refuse_follower_write().map_err(TakeError::Store)?;
        if self.poisoned {
            return Err(TakeError::Store(self.poisoned_err()));
        }
        if self.creation.mode != StoreMode::Holder {
            return Err(TakeError::ModeMismatch);
        }
        let repo = self
            .repo_id()?
            .ok_or_else(|| StoreError::Decode("a holder has no meta/repo_id".into()))?;
        let reader = self.reader();
        let auth = Arc::clone(self.log.authorization());
        let mut plan = crate::take_batch::prepare_history(
            &Receiver {
                reader: &reader,
                log: self.log.readers(),
                auth: &auth,
                end: self.log.end(),
                repo,
                features: &self.features,
            },
            files,
            target,
        )?;
        let written: HashSet<crate::object_refs::ObjectKey> =
            plan.writes.iter().map(|w| w.key()).collect();
        for (raw, payload) in records {
            let key = crate::object_refs::ObjectKey {
                kind: crate::codec::logical_kind(*raw),
                hash: Hash::of(payload),
            };
            if !written.contains(&key) && !reader.has_kind(key.kind, &key.hash)? {
                return Err(TakeError::Stream(
                    crate::stream_error::StreamError::bad_record(
                        0,
                        0,
                        crate::stream_error::Reason::InputChangedDuringTake,
                    )
                    .with_object(Some(key)),
                ));
            }
        }
        drop(reader);
        // the move's refs, then the features ref last: the batch lists `hub_canon` with its
        // first hub ref (D-DZDB7)
        plan.refs.retain(|(n, _)| n != format::REF_STORE_FEATURES);
        plan.refs.extend(refs);
        let current = plan
            .features
            .clone()
            .unwrap_or_else(|| self.features.clone());
        let features = if current.has(format::FEATURE_HUB_CANON) {
            current
        } else {
            current.merged(&[format::registered(format::FEATURE_HUB_CANON)])
        };
        if features != self.features {
            plan.refs
                .push((format::REF_STORE_FEATURES.into(), features.to_json()));
            plan.features = Some(features);
        } else {
            plan.features = None;
        }
        let held = std::mem::replace(&mut self.held, false);
        let sealed = self.seal_take(files, &plan, RefWrite::Move);
        self.held = held;
        sealed?;
        Ok(())
    }

    /// Writes a prepared take (see [`Store::take_batches`], [`Store::take_fetched`]): returns
    /// the log's end after it and the data frames it wrote (none for a complete retry). A take
    /// or move maps nothing (D-1ER84): once its batch is durable, what the log holds unmapped
    /// is left to the next compact (`Store::leave_received`), so the operation's own later
    /// batches and every later ordinary write map none of it.
    fn seal_take<E>(
        &mut self,
        files: &[File],
        plan: &crate::take_batch::Plan,
        how: RefWrite,
    ) -> Result<(Location, u64), crate::take_batch::TakeError<E>> {
        let sealed = self.seal_take_batch(files, plan, how);
        if sealed.is_ok() {
            self.leave_received();
        }
        sealed
    }

    /// The batch of [`Store::seal_take`].
    fn seal_take_batch<E>(
        &mut self,
        files: &[File],
        plan: &crate::take_batch::Plan,
        how: RefWrite,
    ) -> Result<(Location, u64), crate::take_batch::TakeError<E>> {
        use crate::take_batch::TakeError;
        if plan.writes.is_empty() && plan.refs.is_empty() {
            return Ok((self.log.end(), 0));
        }
        let refs = self.ref_items(plan.refs.clone());
        // an answer ref may name a TAG object the plan writes in this batch (the root)
        crate::holder::check_ref_writes(self.creation.mode, &refs, how, |k, h| {
            let key = crate::object_refs::ObjectKey { kind: k, hash: *h };
            Ok(plan.writes.iter().any(|w| w.key() == key) || self.has_kind(k, h)?)
        })?;
        crate::holder::refuse_upgrade_writes(&refs, how)?;
        let epoch = if plan.new_applies {
            Some(
                self.shared
                    .epoch
                    .load(Ordering::Acquire)
                    .checked_add(1)
                    .ok_or(StoreError::RedactionPending)?,
            )
        } else {
            None
        };
        // the features this batch activates are listed by FORMAT before it seals; a failure
        // that rolls the batch back puts FORMAT back (a failed rollback keeps it: the batch may
        // stay in the log, marked)
        let published = match &plan.features {
            Some(f) => self.publish_mirror(f)?,
            None => false,
        };
        let before = self.log.end();
        let appended = self.append_take(files, plan, &refs);
        let (frames, entries) = match appended {
            Ok(a) => a,
            Err(e) => {
                if self.roll_back(before) && published {
                    self.restore_mirror();
                }
                return Err(e);
            }
        };
        // a batch that changes the removal authorization is judged by the store's own
        // bootstrap over the log it makes, before it is synced: a holder's, or a project's,
        // which authorizes a fetch's applies by their portable proofs (D-FNRXT)
        let auth = if plan.redaction {
            let judged = match self.creation.mode {
                StoreMode::Holder => crate::redaction_import::bootstrap_holder(self.log.readers()),
                StoreMode::Project => crate::redaction_io::bootstrap(self.log.readers()),
            };
            match judged {
                Ok(a) => Some(a),
                Err(e) => {
                    if self.roll_back(before) && published {
                        self.restore_mirror();
                    }
                    return Err(TakeError::Store(e));
                }
            }
        } else {
            None
        };
        self.log.crash_point(CrashPoint::BeforeSync);
        if let Err(e) = self.log.sync() {
            if self.roll_back(before) && published {
                self.restore_mirror();
            }
            return Err(TakeError::Store(e.into()));
        }
        self.log.crash_point(CrashPoint::AfterSync);
        let n = frames.len() as u64;
        let Some(auth) = auth else {
            let indexed = if self.take_index_fault() {
                Err(StoreError::Db("injected index failure".into()))
            } else {
                self.index().apply(&entries, self.log.end())
            };
            if let Err(e) = indexed {
                // as a failed write: nothing past `before` is acknowledged
                if self.roll_back(before) && published {
                    self.restore_mirror();
                }
                return Err(TakeError::Store(e));
            }
            self.log.crash_point(CrashPoint::AfterIndex);
            if let Some(f) = &plan.features {
                self.features = f.clone();
            }
            self.writes += 1;
            self.acknowledge(frames);
            return Ok((self.log.end(), n));
        };
        // authorized: the batch is durable, and no error below rolls it back
        self.log.set_authorization(Arc::new(auth));
        if let Some(f) = &plan.features {
            self.features = f.clone();
        }
        if crate::redaction_io::hit(crate::redaction_io::Failpoint::AfterApplySync).is_err() {
            return Err(TakeError::Store(self.pending_failure()));
        }
        if let Some(epoch) = epoch {
            self.advance_epoch(epoch);
        }
        let rebuilt = match self.finish_erasing(false) {
            Ok((_, true)) => Ok(()),
            Ok((_, false)) => self.reindex_after_removal(),
            Err(e) => Err(e),
        };
        if rebuilt.is_err() {
            return Err(TakeError::Store(self.pending_failure()));
        }
        self.writes += 1;
        self.acknowledge(frames);
        Ok((self.log.end(), n))
    }

    /// Appends a prepared take's frames and marker, with no sync: each new record read again
    /// from its file and checked, each drop as its header and zeros, then `refs`. Returns the
    /// kind and hash of every data frame and, for a batch that leaves the authorization as it
    /// is, their index entries. The caller rolls back on error.
    #[allow(clippy::type_complexity)]
    fn append_take<E>(
        &mut self,
        files: &[File],
        plan: &crate::take_batch::Plan,
        refs: &[(u8, Vec<u8>)],
    ) -> Result<(Vec<(u8, Hash)>, Vec<IndexEntry>), crate::take_batch::TakeError<E>> {
        use crate::take_batch::Write;
        let size = plan
            .writes
            .iter()
            .map(|w| HEADER + u64::from(w.len()))
            .chain(refs.iter().map(|(_, p)| HEADER + p.len() as u64))
            .sum::<u64>()
            + HEADER
            + crate::segment::MARKER_MAX;
        self.check_bound()
            .map_err(crate::take_batch::TakeError::Store)?;
        self.log.roll_for_batch(size)?;
        let start = self.log.end();
        let mut frames: Vec<(u8, Hash)> = Vec::new();
        frames
            .try_reserve_exact(plan.writes.len() + refs.len())
            .map_err(|_| crate::stream_error::StreamError::allocation(None, 0))?;
        let mut entries = vec![];
        let mut buf = Vec::new();
        let reader = self.reader();
        let mut r = Resolver::new(&reader);
        let mut redo = BatchRedo::default();
        let derive: crate::plan::Derive<'_> =
            &|r, f| frame_entries(f.kind, f.hash, f.loc, f.payload, r, f.checked);
        for (i, w) in plan.writes.iter().enumerate() {
            if let Some(hook) = self.faults.take_append.as_mut() {
                hook(i as u64);
            }
            match w {
                Write::Present { key, at } => {
                    crate::take_batch::reread(files, at, &mut buf)
                        .map_err(|e| e.with_object(Some(*key)))?;
                    // the verified frame as its source stored it: its raw kind, never the
                    // logical kind of its key
                    let (loc, hash) = self.log.append_unrolled(at.kind, &buf)?;
                    if !plan.redaction {
                        // the count a batch check of these exact bytes found, by the frame's key
                        let checked = plan.index_links.get(&(at.kind, hash)).copied();
                        let es =
                            entries_for_checked_frame(at.kind, hash, loc, &buf, &mut r, checked)?;
                        redo.take(&r, es, &mut entries, at.kind, hash, loc, &buf, checked)?;
                        let logical = crate::codec::logical_kind(at.kind);
                        redo.on_noted(&r, logical, &hash, &mut entries, derive)?;
                    }
                    frames.push((at.kind, hash));
                }
                Write::Dropped {
                    key,
                    raw,
                    len,
                    verify,
                } => {
                    crate::take_batch::verify(files, verify, &mut buf)
                        .map_err(|e| e.with_object(Some(*key)))?;
                    // the removed frame's raw kind, as its source stored it
                    self.log.append_dropped(*raw, &key.hash, *len)?;
                    frames.push((*raw, key.hash));
                }
                Write::Generated { key, raw, .. } => {
                    // a delta the take made for a new legacy landing (`crate::snapshot_upgrade`)
                    let payload = plan.generated.get(key).ok_or_else(|| {
                        StoreError::Decode(format!("the take has no bytes for {key}"))
                    })?;
                    let (loc, hash) = self.log.append_unrolled(*raw, payload)?;
                    if !plan.redaction {
                        let es = entries_for_frame(*raw, hash, loc, payload, &mut r)?;
                        redo.take(&r, es, &mut entries, *raw, hash, loc, payload, None)?;
                        let logical = crate::codec::logical_kind(*raw);
                        redo.on_noted(&r, logical, &hash, &mut entries, derive)?;
                    }
                    frames.push((*raw, hash));
                }
            }
        }
        for (kind, payload) in refs {
            let (loc, hash) = self.log.append_unrolled(*kind, payload)?;
            let es = entries_for_frame(*kind, hash, loc, payload, &mut r)?;
            redo.take(&r, es, &mut entries, *kind, hash, loc, payload, None)?;
            frames.push((*kind, hash));
        }
        // a take writes in dependency order, so this keeps no frame; it keeps the rows the same
        // as a replay's whatever the order
        redo.finish(&r, &mut entries, derive)?;
        self.log.crash_point(CrashPoint::BeforeMarker);
        self.log
            .append_marker(start, frames.iter().map(|(_, h)| h))?;
        Ok((frames, entries))
    }

    /// Test hook: `hook` runs before a take reads and appends each new record, with the number
    /// of records appended so far.
    #[doc(hidden)]
    pub fn on_take_append_for_tests(&mut self, hook: impl FnMut(u64) + Send + 'static) {
        self.faults.take_append = Some(Box::new(hook));
    }

    /// Test hook: writes `items` as the store's own checked writers do (any kind, a removed hash
    /// refused), so a test can place a record of a redaction kind that no checked writer builds,
    /// such as a malformed one, and read it back through a production path.
    #[doc(hidden)]
    pub fn write_guarded_for_tests(
        &mut self,
        items: Vec<(u8, Vec<u8>)>,
    ) -> Result<Vec<Hash>, StoreError> {
        self.write_guarded(items)
    }

    /// Test hook: seals `items`, a landing batch with its REDACTION_APPLY records, through the
    /// checked apply writer (`seal_apply_batch`): the batch is validated exactly as an open
    /// validates a stored one, before anything is written. The store's own landing path
    /// (`land_atomic`) calls that writer after its checks; this hook drives it directly.
    #[doc(hidden)]
    pub fn seal_redaction_batch_for_tests(
        &mut self,
        items: Vec<(u8, Vec<u8>)>,
    ) -> Result<RedactionCounts, StoreError> {
        self.seal_apply_batch(items)
    }

    /// Test hook: forges an active span over the frame at `loc` in the index (an authorization
    /// the log does not hold).
    #[doc(hidden)]
    pub fn forge_active_span_for_tests(
        &mut self,
        loc: Location,
        kind: u8,
        hash: Hash,
        len: u32,
        apply: Hash,
        request: Hash,
    ) -> Result<(), StoreError> {
        let span = crate::index::RedactedSpan {
            loc,
            kind,
            hash,
            len,
            residue: None,
        };
        self.index()
            .forge_active_span_for_tests(&span, &apply, &request)
    }

    /// Test hook: makes the log's validated redaction authorization forget the log's requests
    /// and applies; the authorized holes and their residues stay.
    #[doc(hidden)]
    pub fn forget_redaction_authorization_for_tests(&mut self) {
        let mut auth = (**self.log.authorization()).clone();
        auth.applies.clear();
        auth.requests.clear();
        self.log.set_authorization(Arc::new(auth));
    }

    /// Test hook: the open's check of the index's redaction rows against the log's validated
    /// authorization, from the index's `indexed_upto`.
    #[doc(hidden)]
    pub fn check_redaction_index_for_tests(&mut self) -> Result<(), StoreError> {
        let upto = self.index().indexed_upto()?;
        self.ensure_redaction_index(upto).map(|_| ())
    }

    /// Test hook: empties the index's applied, active and span tables (an index that forgot the
    /// log's authorization).
    #[doc(hidden)]
    pub fn clear_redaction_rows_for_tests(&mut self) -> Result<(), StoreError> {
        self.index().clear_redaction_rows_for_tests()
    }
}

/// A `put` value seen as the block or change it serializes as, if `put` can check it.
enum TypedRecord<'a> {
    Block(&'a Block),
    Change(&'a Change),
    Other,
}

/// The block or change behind `any`: bare, boxed or a `'static` reference. Every wrapper `put`
/// accepts for a `BLOCK` or a `CHANGE` is listed here; a wrapper not listed is `Other`.
fn typed_record(any: &dyn std::any::Any) -> TypedRecord<'_> {
    if let Some(b) = any.downcast_ref::<Block>() {
        TypedRecord::Block(b)
    } else if let Some(b) = any.downcast_ref::<Box<Block>>() {
        TypedRecord::Block(b)
    } else if let Some(b) = any.downcast_ref::<&'static Block>() {
        TypedRecord::Block(b)
    } else if let Some(c) = any.downcast_ref::<Change>() {
        TypedRecord::Change(c)
    } else if let Some(c) = any.downcast_ref::<Box<Change>>() {
        TypedRecord::Change(c)
    } else if let Some(c) = any.downcast_ref::<&'static Change>() {
        TypedRecord::Change(c)
    } else {
        TypedRecord::Other
    }
}

/// The refusal of a `put` value whose read identity cannot be checked for `kind`.
fn unchecked_put(kind: u8) -> StoreError {
    let want = if kind == kinds::BLOCK {
        "Block"
    } else {
        "Change"
    };
    StoreError::Refused(format!(
        "put of kind {kind} takes a {want}, bare, boxed or as a 'static reference: \
         another value's read identity cannot be checked"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{FeatureClass, StoreFeature, StoreFeatures, UpgradeReceipt};

    /// r6913: the bytes of one row of the fill that overruns the index cache, and the rows: 8
    /// MiB past the cap.
    const FILL_ROW: usize = 1 << 20;
    const FILL_ROWS: usize = crate::index::INDEX_CACHE_BYTES / FILL_ROW + 8;

    /// r6913: every index database the store opens caches at most `INDEX_CACHE_BYTES` of pages,
    /// and the store reports what that cache holds among its capped caches. Pages past the cap
    /// are written through each open path (create, a reopen after a check, a reindex) and to an
    /// in-memory index: the cache fills (at least half the cap held) and stays within the cap.
    #[test]
    fn r6913_index_cache_is_capped_and_reported() {
        use crate::index::INDEX_CACHE_BYTES;
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("s");
        let check = |s: &Store, how: &str| {
            s.reader()
                .index()
                .fill_cache_for_tests(FILL_ROWS, FILL_ROW, 8);
            let r = s.reader();
            let held = r.index_cache_bytes();
            eprintln!("{how}: the index cache holds {held} B after the fill");
            assert!(
                (INDEX_CACHE_BYTES / 2..=INDEX_CACHE_BYTES).contains(&held),
                "{how}: the index cache holds {held} B, the cap is {INDEX_CACHE_BYTES}"
            );
            assert_eq!(
                r.capped_cache_bytes(),
                r.map_cache_bytes() + held,
                "{how}: the report counts the index cache"
            );
        };
        let mut s = Store::create(&dir).unwrap();
        for i in 0..8 {
            s.put_blob(format!("blob {i}").as_bytes()).unwrap();
        }
        let r = s.reader();
        let written = r.index_cache_bytes();
        assert!(written > 0, "the pages the writes made are cached");
        assert_eq!(r.capped_cache_bytes(), r.map_cache_bytes() + written);
        drop(r);
        check(&s, "created");
        drop(s);
        let mut s = Store::open(&dir).unwrap();
        check(&s, "reopened");
        s.reindex().unwrap();
        check(&s, "reindexed");
        drop(s);
        let mem = crate::index::Index::in_memory().unwrap();
        mem.fill_cache_for_tests(FILL_ROWS, FILL_ROW, 8);
        let held = mem.cache_bytes();
        assert!(
            (INDEX_CACHE_BYTES / 2..=INDEX_CACHE_BYTES).contains(&held),
            "in memory: the index cache holds {held} B"
        );
    }

    fn r6913_prov() -> rdy_model::Provenance {
        rdy_model::Provenance {
            actor: "agent:a".into(),
            run: Some("r".into()),
            role: rdy_model::Role::Writer,
            at_ms: 7,
        }
    }

    /// r6913: commits a block `id` to view `view`.
    fn r6913_commit(s: &mut Store, view: &str, id: &str) -> Hash {
        let block = rdy_model::Block {
            id: rdy_model::BlockId::parse(id).unwrap(),
            block_type: "claim".into(),
            parent: None,
            order: "V".into(),
            fields: Default::default(),
            body: "body".into(),
            links: Default::default(),
            pins: Default::default(),
            foreign: Default::default(),
            read_identity: None,
        };
        let change = rdy_model::Change {
            view: view.into(),
            ops: vec![rdy_model::Op::Create { block }],
            deps: vec![],
            provenance: r6913_prov(),
            justification: None,
            message: String::new(),
            links: Default::default(),
            read_identity: None,
        };
        s.commit_to_view(view, change).unwrap()
    }

    /// r6913: the view names of the included-set pins, more than the cache keeps.
    fn r6913_names() -> Vec<String> {
        (0..StoreReader::INCLUDED_SETS_MAX + 36)
            .map(|i| format!("v-{i:03}"))
            .collect()
    }

    /// r6913: the store's included sets keep at most `INCLUDED_SETS_MAX` view names, the least
    /// recently read dropped first. Each view is read in turn, and the first is read again after
    /// each: the cache never holds more than the bound, and at the end it holds the first view
    /// and the views read last.
    #[test]
    fn r6913_included_sets_keep_at_most_the_bound() {
        let base = tempfile::tempdir().unwrap();
        let mut s = Store::create(&base.path().join("s")).unwrap();
        let names = r6913_names();
        for (i, n) in names.iter().enumerate() {
            r6913_commit(&mut s, n, &format!("c-{:05}", i + 1));
        }
        s.reindex().unwrap();
        let r = s.reader();
        assert!(
            r.included_sets_for_tests().is_empty(),
            "a reindex clears it"
        );
        for (i, n) in names.iter().enumerate() {
            assert_eq!(r.included(n).unwrap().len(), 1);
            r.included(&names[0]).unwrap();
            let kept = r.included_sets_for_tests();
            assert!(
                kept.len() <= StoreReader::INCLUDED_SETS_MAX,
                "after {} views read, {} names kept",
                i + 1,
                kept.len()
            );
            assert!(kept.contains(n) && kept.contains(&names[0]));
        }
        let mut expected: Vec<String> =
            names[names.len() - (StoreReader::INCLUDED_SETS_MAX - 1)..].to_vec();
        expected.insert(0, names[0].clone());
        assert_eq!(r.included_sets_for_tests(), expected);
    }

    /// r6913: a view whose included set the bound dropped reads the same set as a fresh walk
    /// (a reopened store, whose cache is empty), before and after more ops on it, and so do the
    /// views the cache kept.
    #[test]
    fn r6913_evicted_included_set_equals_a_fresh_walk() {
        use crate::view::ViewOpKind;
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("s");
        let mut s = Store::create(&dir).unwrap();
        let names = r6913_names();
        let mut id = 0;
        let mut next = || {
            id += 1;
            format!("c-{id:05}")
        };
        for (i, n) in names.iter().enumerate() {
            let mut cs = vec![];
            for _ in 0..1 + i % 3 {
                cs.push(r6913_commit(&mut s, n, &next()));
            }
            if i % 2 == 0 {
                s.view_append(
                    n,
                    vec![ViewOpKind::Exclude {
                        changes: vec![cs[0]],
                    }],
                    &r6913_prov(),
                )
                .unwrap();
            }
        }
        // the sets a fresh store walks for every view: a reopen starts with no set cached
        let fresh = |s: Store| -> (Store, Vec<Vec<Hash>>) {
            drop(s);
            let s = Store::open(&dir).unwrap();
            let r = s.reader();
            assert!(r.included_sets_for_tests().is_empty());
            let sets = names
                .iter()
                .map(|n| r.included(n).unwrap().as_ref().clone())
                .collect();
            drop(r);
            (s, sets)
        };
        // the reopened store kept the names it read last: each first read below drops one
        let (mut s, walked) = fresh(s);
        let r = s.reader();
        for (n, w) in names.iter().zip(&walked) {
            assert_eq!(r.included(n).unwrap().as_ref(), w, "{n}: the first read");
        }
        assert!(
            !r.included_sets_for_tests().contains(&names[0]),
            "the first view read was dropped"
        );
        for (n, w) in names.iter().zip(&walked) {
            assert_eq!(r.included(n).unwrap().as_ref(), w, "{n}: read again");
        }
        drop(r);
        // more ops on a dropped view and on a kept one: each read walks to its cached head or
        // to a checkpoint, and gives the fresh walk's set
        for n in [&names[0], &names[1], &names[names.len() - 1]] {
            let c = r6913_commit(&mut s, n, &next());
            s.view_append(
                n,
                vec![ViewOpKind::Exclude { changes: vec![c] }],
                &r6913_prov(),
            )
            .unwrap();
            r6913_commit(&mut s, n, &next());
        }
        let r = s.reader();
        let after: Vec<Vec<Hash>> = names
            .iter()
            .map(|n| r.included(n).unwrap().as_ref().clone())
            .collect();
        drop(r);
        let (_s, now) = fresh(s);
        assert_eq!(after, now);
        assert_ne!(after[0], walked[0], "the first view moved");
    }

    /// ok1: the upgrade transaction's commit writes exactly the features and receipt refs in one
    /// unheld batch, after the receipt's own checks, and returns that batch's marker hash.
    #[test]
    fn ok1_upgrade_refs_commit_in_one_checked_batch() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("s");
        let mut s = Store::create(&dir).unwrap();
        let lock = s._lock.clone();
        assert!(
            lock.guards(&dir),
            "the store's own lock guards its directory"
        );
        let to = StoreFeatures::of(vec![StoreFeature {
            name: "test_upgrade".into(),
            class: FeatureClass::Compatible,
            required_rdy: "1.0.0".into(),
        }]);
        let receipt = |from: Hash, to: Hash, end: Location| UpgradeReceipt {
            from,
            to,
            steps: vec!["test_upgrade".into()],
            source_end: end,
            backup: format!(".store-upgrade-{}-{}", "a".repeat(64), "b".repeat(64)),
        };
        let end = s.log_end();
        let from = s.features().hash();
        // each check refuses before anything is appended
        for bad in [
            receipt(
                from,
                to.hash(),
                Location {
                    segment: 0,
                    offset: 1,
                },
            ),
            receipt(Hash([1; 32]), to.hash(), end),
            receipt(from, Hash([2; 32]), end),
            UpgradeReceipt {
                backup: "backup".into(),
                ..receipt(from, to.hash(), end)
            },
        ] {
            assert!(matches!(
                s.commit_upgrade_refs(&to, &bad.to_json()),
                Err(StoreError::Refused(_))
            ));
            assert_eq!(s.log_end(), end, "nothing is appended");
        }
        s.set_held(true).unwrap();
        s.put_blob(b"held").unwrap();
        assert!(
            s.commit_upgrade_refs(&to, b"{}").is_err(),
            "a held batch is open"
        );
        s.set_held(false).unwrap();
        let end = s.log_end();
        let good = receipt(from, to.hash(), end);
        let marker = s.commit_upgrade_refs(&to, &good.to_json()).unwrap();
        let batch: Vec<u8> = s.last_batch().iter().map(|(k, _)| *k).collect();
        assert_eq!(batch, [kinds::REF_UPDATE, kinds::REF_UPDATE]);
        assert_eq!(
            s.get_ref(crate::format::REF_STORE_FEATURES).unwrap(),
            Some(to.to_json())
        );
        assert_eq!(
            s.get_ref(crate::format::REF_UPGRADE).unwrap(),
            Some(good.to_json())
        );
        assert_eq!(s.features(), &to);
        let mut last = None;
        s.log
            .for_each_from(end, |_, kind, hash, _, _| {
                if kind == kinds::BATCH_COMMIT {
                    last = Some(hash);
                }
                Ok::<(), StoreError>(())
            })
            .unwrap();
        assert_eq!(last, Some(marker), "the batch's marker hash");
        s.reader().check_meta().unwrap();
        drop((s, lock));
        let old = std::fs::read(dir.join(crate::format::FEATURES_FILE)).unwrap();
        // FORMAT still mirrors the old manifest: the mirror is the upgrade's to publish. The
        // upgrade's own open accepts the store, as the receipt explains the difference, and
        // leaves FORMAT as it is.
        let s = Store::open_unupgraded_locked(&dir, &StoreLock::take(&dir).unwrap()).unwrap();
        assert_eq!(s.features(), &to);
        drop(s);
        assert_eq!(
            std::fs::read(dir.join(crate::format::FEATURES_FILE)).unwrap(),
            old
        );
    }

    /// ok1: when the upgrade batch rolls to a new segment, the hash returned is the marker the
    /// log wrote there.
    #[test]
    fn ok1_upgrade_refs_return_the_marker_across_a_segment_roll() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("s");
        let mut s = Store::create(&dir).unwrap();
        s.set_segment_max(1);
        let to = StoreFeatures::of(vec![StoreFeature {
            name: "test_upgrade".into(),
            class: FeatureClass::Compatible,
            required_rdy: "1.0.0".into(),
        }]);
        let end = s.log_end();
        let receipt = UpgradeReceipt {
            from: s.features().hash(),
            to: to.hash(),
            steps: vec!["test_upgrade".into()],
            source_end: end,
            backup: format!(".store-upgrade-{}-{}", "a".repeat(64), "b".repeat(64)),
        };
        let marker = s.commit_upgrade_refs(&to, &receipt.to_json()).unwrap();
        let now = s.log_end();
        assert_eq!(now.segment, end.segment + 1, "the batch rolled");
        let frames = s
            .log
            .scan_from(Location {
                segment: now.segment,
                offset: 0,
            })
            .unwrap();
        let (_, kind, hash) = *frames.last().unwrap();
        assert_eq!(kind, kinds::BATCH_COMMIT);
        assert_eq!(marker, hash, "the marker the log wrote");
    }

    /// rdb7 (ruling task-7 Round 3, N2): a mark that cannot be read counts as set, so the reindex
    /// zeroes the old index rather than skip it.
    #[test]
    fn rdb7_an_unreadable_erase_due_mark_zeroes_the_old_index() {
        let unreadable = || Err(StoreError::Db("injected meta read failure".into()));
        assert!(erase_old_due(false, unreadable()));
        assert!(erase_old_due(true, unreadable()));
        assert!(erase_old_due(false, Ok(true)));
        assert!(!erase_old_due(false, Ok(false)));
    }

    #[test]
    fn msw4_store_drop_never_uses_eprintln() {
        let src = include_str!("store.rs");
        let start = src.find("impl Drop for Store").unwrap();
        let end = start + src[start..].find("\n}\n").unwrap();
        assert!(
            !src[start..end].contains("eprintln!"),
            "{}",
            &src[start..end]
        );
    }

    /// D-77GYQ: the bounded accessor names the end of the last sealed batch and that batch's
    /// marker, the frame that ends there; an open held batch leaves both where they were, and a
    /// reopen reads the same.
    #[test]
    fn r68010_last_sealed_frame_is_the_marker_at_the_sealed_end() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("s");
        let mut s = Store::create(&dir).unwrap();
        s.write(vec![(kinds::ANSWER, vec![1])]).unwrap();
        let end = s.log_end();
        let (at, h) = s
            .last_sealed_frame()
            .unwrap()
            .expect("a marker ends the log");
        assert_eq!(at, end);
        let start = Location {
            segment: end.segment,
            offset: 0,
        };
        let frames = s.log.scan_from(start).unwrap();
        let (loc, kind, last) = *frames.last().unwrap();
        assert_eq!((kind, last), (kinds::BATCH_COMMIT, h));
        assert!(loc.offset < end.offset);
        s.set_held(true).unwrap();
        s.write(vec![(kinds::ANSWER, vec![2])]).unwrap();
        assert!(s.open_batch().is_some(), "the write is held");
        assert_eq!(s.last_sealed_frame().unwrap(), Some((end, h)));
        s.seal(vec![]).unwrap();
        let (at2, h2) = s.last_sealed_frame().unwrap().unwrap();
        assert_eq!(at2, s.log_end());
        assert_ne!((at2, h2), (end, h));
        s.close().unwrap();
        let s = Store::open(&dir).unwrap();
        assert_eq!(s.last_sealed_frame().unwrap(), Some((at2, h2)));
    }
}
