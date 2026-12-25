use crate::error::{StoreError, db};
use crate::kinds;
use crate::segment::Location;
use rdy_model::{BlockId, Hash};
use redb::{
    Database, Durability, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
    TableHandle,
};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

mod held;
mod stage;
mod view;

/// The page cache of every index database the store opens, in bytes: 64 MiB, the figure of the
/// landing-map cache's cap ([`crate::snapshot::MAP_CACHE_BYTES`]). redb's default is 1 GiB per
/// database, and the pages a session writes stay cached until the database closes, so a
/// long-lived process would hold up to that. A constant, not a setting. An in-memory index
/// ([`Index::in_memory`]) is capped the same way: its backend already holds every page, and the
/// cache would hold a second copy of each one read or written.
pub const INDEX_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// A redb builder with the index's page cache capped at [`INDEX_CACHE_BYTES`]: every index
/// database opens through it.
fn capped_builder() -> redb::Builder {
    let mut b = redb::Builder::new();
    b.set_cache_size(INDEX_CACHE_BYTES);
    b
}

/// Commits `w`. `durable` says whether `w` keeps redb's default durability (`Immediate`): such
/// a commit is counted ([`crate::durable_count`]); one set to `Durability::None` is not.
fn commit(w: IndexWrite<'_>, durable: bool) -> Result<(), StoreError> {
    let IndexWrite {
        txn,
        _gate: gate,
        #[cfg(test)]
        probe,
    } = w;
    #[cfg(test)]
    if let Some(p) = &probe {
        p(GateEvent::Dirty);
    }
    let out = commit_txn(txn, durable);
    #[cfg(test)]
    if let Some(p) = &probe {
        p(GateEvent::Committed);
    }
    // the gate goes only once the commit has ended
    drop(gate);
    out
}

/// [`commit`] of a transaction no other handle shares yet (`Index::with_tables`).
fn commit_txn(w: redb::WriteTransaction, durable: bool) -> Result<(), StoreError> {
    w.commit().map_err(db)?;
    if durable {
        crate::durable_count::index_committed();
    }
    Ok(())
}

pub use held::HeldRead;
pub use stage::IndexDelta;
use stage::{Def, TableRows, TableSource, Tbl, text_key};
pub(crate) use view::IndexOverlay;
use view::{IndexView, ReadTables, ViewTable, ViewTxn};

/// hash -> the location of the first frame written with that hash, of whatever kind (untyped reads).
const OBJECTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("objects");
/// hash (32 bytes) followed by the kind byte -> the location of that kind's object with that hash.
const TYPED: TableDefinition<&[u8], &[u8]> = TableDefinition::new("typed");
/// a version hash, then the hash of a change that produced it -> empty: every producer of every
/// version, since two changes (in two views, or a view and a landing) can write identical bytes.
const PRODUCERS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("producers");
/// a view name's UTF-8 bytes, a 0x00 byte, then the op hash -> empty: the ops of each view.
const VIEW_OPS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("view_ops");
/// change hash -> the oldest landing of current canon's chain that carries it, or that carries a
/// change whose `links.replayed_from` chain reaches it (D-QCE8M, D-NME32). Derived from canon:
/// a canon move and its rows commit together ([`follow_canon`]). A replay link that arrives
/// after its change's row gives the sources that landing too ([`land_sources`]). A chain that
/// left canon lands nothing.
const LANDED: TableDefinition<&[u8], &[u8]> = TableDefinition::new("landed");
/// A landing's hash -> what its LANDING frame names: a byte 0 (no `prev`) or 1 and `prev`, then
/// the hashes of the changes it carries. A canon move reads it to update [`LANDED`].
const LANDING_CARRIES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("landing_carries");
/// A change's hash -> the change its `links.replayed_from` names (a pull or a view replay).
const REPLAYS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("replays");
/// A change's hash, then the hash of a landing whose LANDING frame carries it -> empty: every
/// carrier of every change, on canon or not. The history readers read it with a log bound
/// ([`Index::first_carrier`]): which landing first carried a change, as the log stood then,
/// whatever canon is now (D-QCE8M reader audit, Task 3b).
const CARRIERS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("carriers");
/// a block id's string bytes, a 0x00 byte, then the hash of a change that deletes it -> empty.
const DELETERS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("deleters");
const REFS: TableDefinition<&str, &[u8]> = TableDefinition::new("refs");
/// An open tension's id (32 bytes) -> the hash of the TRANSITION record that opened it: what the
/// log's tension moves fold to (plan M2e2, D-Z0EMP).
const OPEN_TENSIONS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("open_tensions");
/// An open suspect's key (`transition::suspect_key`, 32 bytes) -> the hash of the TRANSITION
/// record that made it new: what the log's suspect moves fold to.
const OPEN_SUSPECTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("open_suspects");
/// An `open/<view>` ref that names an open proposal -> its value (the proposal's stable hash):
/// the refs of that prefix whose value is not empty. A landing empties its view's ref, which
/// `refs` keeps (a dump lists it) and this table drops (final review fix round 1, R5), so the
/// open proposals are read without reading every view that ever proposed. Derived from the
/// refs, so a replay of the log rebuilds it.
const OPEN_PROPOSALS: TableDefinition<&str, &[u8]> = TableDefinition::new("open_proposals");
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
/// A carrier change's hash -> the hash of the first redaction request logged for it.
const REDACTION_CARRIERS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("redaction_carriers");
/// Every request's items, derived when the request is logged and before any apply. Key: the
/// request's hash, then 0x00, the kind byte and the object's hash -> the residue's hash (or empty):
/// every object it removes (block versions, changes, chunks) and every blob manifest it names. Key:
/// the request's hash, then 0x01 and a frame location (`loc_key`) -> the kind byte, the object's
/// hash, the payload length (u32 little-endian) and the residue's hash (or nothing): every frame
/// payload it removes. No value holds a payload.
const REDACTION_ITEMS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("redaction_items");
/// An object's hash, its kind byte, then the hash of a request that names it -> empty: the
/// requests of each object, applied or not.
const REDACTION_OBJECTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("redaction_objects");
/// A request's hash -> the hash of the first apply record that activated it, then that record's
/// location (`loc_key`).
const REDACTION_APPLIED: TableDefinition<&[u8], &[u8]> = TableDefinition::new("redaction_applied");
/// The active mask by object: an object's hash and kind byte (as `typed`) -> the request, the apply
/// record and its location, then the residue's hash (or nothing). The earliest apply in log order
/// keeps an object. A carried record's `held: false` span's object is a row too, with the carried
/// record and its location in the apply's place, until an apply holds the object.
const REDACTION_ACTIVE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("redaction_active");
/// The span index, and the active mask by frame: a frame location (`loc_key`) -> the apply record,
/// the request, the kind byte, the object's hash, the payload length (u32 little-endian) and the
/// residue's hash (or nothing). The earliest apply in log order keeps a frame. While no apply
/// covers a frame that a carried record names, its row is the carried record's: the carried
/// record in the apply's place, its source request, the span, then one more byte, the span's
/// `held` flag (0 or 1). The first carried record in log order keeps the frame, except that a
/// `held: false` span takes over a `held: true` row; an apply that covers the frame replaces any
/// carried row. An apply's row and a `held: false` row mask the frame; a `held: true` row is
/// provenance only, and masks nothing.
const REDACTION_SPANS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("redaction_spans");
/// The places of the validated carried records (kind REDACTION_CARRIED): a record frame's
/// location (`loc_key`) -> its hash. One row per physical record, so a reader finds every
/// carried record in physical order without a walk of the log.
const REDACTION_CARRIED_AT: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("redaction_carried_at");
/// A signature's subject (32 bytes), then the signature's hash (32 bytes) -> empty: every
/// signature of every subject (kind SIGNATURE, D-1Z951), derived from the frames alone.
const SIGNATURES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("signatures");
/// A landing's hash (32 bytes) -> its seal's hash (32 bytes) and the seal's location (`loc_key`):
/// the first sealed PLAN that names the landing (kind PLAN, p-CST21).
const PLAN_SEALS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("plan_seals");
/// A landing's hash (32 bytes) -> its snapshot delta's hash (32 bytes) and the delta's location
/// (`loc_key`): the first SNAPSHOT_DELTA frame that names the landing (kind SNAPSHOT_DELTA,
/// D-RP6SM), derived from that frame alone. A later copy of the same delta keeps the row; a
/// distinct delta of the same landing is refused.
const SNAPSHOT_DELTAS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("snapshot_deltas");
/// A decision id's string bytes, a 0x00 byte, then its landing's location (`loc_key`) -> the
/// seal's hash and the seal's location: every seal that names the decision, in landing order.
const PLAN_DECISIONS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("plan_decisions");
/// A block id's string bytes, a 0x00 byte, then a cause id's string bytes -> the latest accepted
/// deferral of the pair (`plan::DeferralRow`, postcard): its source and its first clear.
const PLAN_DEFERRALS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("plan_deferrals");
/// A proposal version's hash (32 bytes) -> the hash of its bound (unsealed) plan version and that
/// version's location: the first such version.
const PLAN_PROPOSALS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("plan_proposals");
/// A proposal version's hash (32 bytes), then an ASSESSMENT's location (`loc_key`) -> that
/// assessment's hash (D-ME2HD): every assessment of every version, in log order, so the newest
/// before any log end is one range read.
const ASSESSMENT_PROPOSALS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("assessment_proposals");
/// A landing's hash (32 bytes), then a DISPUTE's location (`loc_key`) -> that dispute's hash
/// (D-ZWP7Q): every dispute of every landing, in log order, so a landing's disputes before any
/// log end are one range read.
const DISPUTE_LANDINGS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("dispute_landings");
/// A dispute's hash (32 bytes), then a DISPUTE_RESOLUTION's location (`loc_key`) -> that
/// resolution's hash: every resolution of every dispute, in log order.
const DISPUTE_RESOLUTIONS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("dispute_resolutions");
/// The holder's capacity counts (TASK-2340), derived from the log in log order so a reindex
/// rebuilds them: key `objects` -> the number of distinct (kind, hash) keys of portable kinds the
/// index holds; key `edges` -> the sum, over those keys, of the object links
/// (`portable_refs_of`) of the first frame indexed for each, as the holder check counts links
/// (a later frame of the same key adds nothing, in the same commit or a later one). Both are
/// u64 little-endian. They are upper bounds of what the holder check reads
/// (`crate::check_holder`): it reads at most every held object, and follows each one's links
/// once. The edge count follows the holder check's own counting with no feature (a landing links
/// its `state`). Three more keys, each written once it is not zero, keep what a holder under
/// `snapshot_delta` takes back off ([`Index::holder_counts_under`]): `snapshot_objects` (the
/// SNAPSHOT keys among `objects`), `snapshot_edges` (their links among `edges`) and
/// `state_edges` (the landings among `objects` whose links were charged, each of which links
/// its `state` once). Under the feature the holder check reaches no SNAPSHOT through a landing.
const HOLDER_COUNTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("holder_counts");
/// The [`HOLDER_COUNTS`] key of the object count.
const OBJECTS_COUNT_KEY: &[u8] = b"objects";
/// The [`HOLDER_COUNTS`] key of the edge count.
const EDGES_COUNT_KEY: &[u8] = b"edges";
/// The [`HOLDER_COUNTS`] key of the SNAPSHOT objects among the object count.
const SNAPSHOT_OBJECTS_KEY: &[u8] = b"snapshot_objects";
/// The [`HOLDER_COUNTS`] key of the SNAPSHOT links among the edge count.
const SNAPSHOT_EDGES_KEY: &[u8] = b"snapshot_edges";
/// The [`HOLDER_COUNTS`] key of the landing `state` links among the edge count.
const STATE_EDGES_KEY: &[u8] = b"state_edges";
/// A landing's hash (32 bytes) -> its chain depth, u64 little-endian (TASK-2340): one for a
/// landing with no `prev`, else its `prev`'s depth plus one, the chain length the holder check
/// reads. Only a landing whose whole chain the index holds has a row; one whose `prev` has no
/// row yet waits in [`LANDING_WAITS`] and gets its row when that `prev` gets its own. So the
/// rows depend only on which landings are indexed, never on their order or on commit bounds.
const LANDING_DEPTHS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("landing_depths");
/// The landings that wait for a depth (TASK-2340): key `prev` (32 bytes) || landing (32 bytes)
/// -> empty, for each indexed landing whose `prev` has no [`LANDING_DEPTHS`] row. When `prev`
/// gets its row, its waiting landings get theirs (and their own waiting landings, in turn), and
/// leave this table.
const LANDING_WAITS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("landing_waits");
/// The `meta` key that holds the `indexed_upto` at which the capacity counts ([`HOLDER_COUNTS`],
/// [`LANDING_DEPTHS`], [`LANDING_WAITS`]) were last kept, written in the same commit as
/// `indexed_upto`. Only a writer that keeps the counts writes it; an older rdy moves
/// `indexed_upto` alone. So an index whose two positions differ (or that has no `counts_upto`)
/// has counts behind its log ([`Index::counts_behind`]), and the store's open rebuilds it from
/// the log (known issue 2309). That is not damage: the index opens, and its `indexed_upto` stays
/// the log's floor until the rebuilt index replaces it.
const COUNTS_UPTO_KEY: &str = "counts_upto";
/// The `meta` key that holds the revision of the derived [`LANDED`] rows: [`LANDED_REVISION`]
/// in an index this rdy built. An index that applied a write and holds another value, or none,
/// is an earlier rdy's, whose rows follow the first landing in log order: the open replaces it
/// and rebuilds it from the log (`Checked::Outdated`).
const LANDED_REVISION_KEY: &str = "landed_revision";
/// The revision of [`LANDED`]'s rule: rows follow current canon and replay ancestry, and
/// [`CARRIERS`] holds every carrier (revision 2).
const LANDED_REVISION: &[u8] = &[2];
/// The `meta` key that holds the `indexed_upto` at which [`LANDED`] was last kept by this rule,
/// written in the same commit as `indexed_upto`. An older rdy moves `indexed_upto` alone, with
/// rows by its own rule, so an index whose two positions differ has landed rows behind its log
/// ([`Index::landed_behind`]), and the store's open rebuilds it from the log.
const LANDED_UPTO_KEY: &str = "landed_upto";
/// The `meta` key that holds the location (`loc_key`) of the log's first CHANGE whose links
/// record a briefing; absent while no such change is indexed.
const FIRST_BRIEFED_CHANGE_KEY: &str = "first_briefed_change";
/// A diagram's cache key (D-XM8MP; diagram_cache.rs) -> its drawing: tag, payload hash, payload. Derived from drawing, not from the log: a reindex starts it empty.
const DIAGRAMS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("diagrams");
/// The `meta` key that holds the diagram cache's counted bytes, 8 bytes little-endian.
pub(crate) const DIAGRAM_COUNT_KEY: &str = "diagram_cache_bytes";
/// The `meta` key set when an index applies a redaction apply and removed when it is built from
/// the log's start (`Index::erase_due`).
const ERASE_DUE_KEY: &str = "erase_due";
/// The prefix of the refs [`OPEN_PROPOSALS`] mirrors.
const OPEN_PREFIX: &str = "open/";

/// The rows of the two dispute tables, decoded ([`Index::dispute_rows`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DisputeRows {
    /// (landing, the dispute's location) -> the dispute
    pub(crate) disputes: BTreeMap<(Hash, Location), Hash>,
    /// (dispute, the resolution's location) -> the resolution
    pub(crate) resolutions: BTreeMap<(Hash, Location), Hash>,
}

impl DisputeRows {
    /// These rows with every row whose record lies at or after `upto` left out.
    pub(crate) fn before(mut self, upto: Location) -> DisputeRows {
        self.disputes.retain(|(_, at), _| *at < upto);
        self.resolutions.retain(|(_, at), _| *at < upto);
        self
    }
}

pub enum IndexEntry {
    /// An object frame: indexed by (kind, hash), and by hash alone if it is the first frame
    /// written with that hash.
    Object {
        kind: u8,
        hash: Hash,
        loc: Location,
    },
    /// The object links (`portable_refs_of`) of the present frame of (kind, hash) just indexed:
    /// added to the holder's edge count when that frame was the key's first (TASK-2340). It
    /// follows that frame's `Object` entry, with no other `Object` entry of the key between.
    Links {
        kind: u8,
        hash: Hash,
        links: u64,
    },
    /// A landing and the landing before it: the landing's chain depth is its `prev`'s plus one
    /// (TASK-2340), in whatever order the two are indexed ([`LANDING_WAITS`]).
    LandingDepth {
        landing: Hash,
        prev: Option<Hash>,
    },
    /// `change` has an op that produces `version`; a version keeps every producer.
    Producer {
        version: Hash,
        change: Hash,
    },
    Ref(String, Vec<u8>),
    /// `op` is one of `view`'s chain ops.
    ViewOp {
        view: String,
        op: Hash,
    },
    /// A raw [`LANDED`] row: `change` reads landed by `landing`, unless it already has a row.
    /// No frame gives it; the rows follow canon ([`IndexEntry::Ref`] of `canon`).
    Landed {
        change: Hash,
        landing: Hash,
    },
    /// A LANDING frame: `landing` names `prev` and carries `changes`.
    LandingCarries {
        landing: Hash,
        prev: Option<Hash>,
        changes: Vec<Hash>,
    },
    /// A CHANGE frame whose `links.replayed_from` is set: `change` replays `source`.
    Replay {
        change: Hash,
        source: Hash,
    },
    /// `change` has an op that deletes `block`.
    Deleted {
        block: BlockId,
        change: Hash,
    },
    /// TRANSITION record `record` opened tension `id`.
    TensionOpen {
        id: Hash,
        record: Hash,
    },
    /// A TRANSITION record resolved tension `id`.
    TensionShut {
        id: Hash,
    },
    /// TRANSITION record `record` made the suspect with key `key` new.
    SuspectOpen {
        key: Hash,
        record: Hash,
    },
    /// A TRANSITION record made the suspect with key `key` gone.
    SuspectShut {
        key: Hash,
    },
    /// Redaction request `request` (kind REDACTION), carried by change `carrier`: the objects it
    /// removes or names (kind, hash, residue) and the frame payloads it removes.
    RedactionRequest {
        request: Hash,
        carrier: Hash,
        objects: Vec<(u8, Hash, Option<Hash>)>,
        spans: Vec<RedactedSpan>,
    },
    /// Apply record `apply`, at `loc`, activates request `request`. A request it does not follow
    /// in the log is damage: `RedactionCorrupt` at `loc`.
    RedactionApply {
        apply: Hash,
        request: Hash,
        loc: Location,
    },
    /// SIGNATURE record `signature` names `subject`; every signature of a subject is kept.
    Signature {
        subject: Hash,
        signature: Hash,
    },
    /// Sealed PLAN `seal`, at `at`, seals landing `landing`; the first seal of a landing is kept.
    PlanSeal {
        landing: Hash,
        seal: Hash,
        at: Location,
    },
    /// SNAPSHOT_DELTA `delta`, at `at`, records the snapshot of landing `landing`: the first
    /// frame of a landing's delta is kept, and a distinct delta of the same landing is refused.
    SnapshotDelta {
        landing: Hash,
        delta: Hash,
        at: Location,
    },
    /// Sealed PLAN `seal`, at `at`, names `decision`; its landing is at `landing_at`.
    PlanDecision {
        decision: BlockId,
        landing_at: Location,
        seal: Hash,
        at: Location,
    },
    /// Unsealed PLAN `plan`, at `at`, is bound to proposal version `proposal`; the first is kept.
    PlanProposal {
        proposal: Hash,
        plan: Hash,
        at: Location,
    },
    /// ASSESSMENT `assessment`, at `at`, assesses proposal version `proposal`; every one is kept.
    AssessmentProposal {
        proposal: Hash,
        assessment: Hash,
        at: Location,
    },
    /// DISPUTE `dispute`, at `at`, disputes landing `landing`; every one is kept.
    DisputeLanding {
        landing: Hash,
        dispute: Hash,
        at: Location,
    },
    /// DISPUTE_RESOLUTION `resolution`, at `at`, resolves dispute `dispute`; every one is kept.
    DisputeResolved {
        dispute: Hash,
        resolution: Hash,
        at: Location,
    },
    /// A CHANGE at `at` records a briefing in its links; the first such location is kept.
    BriefedChange {
        at: Location,
    },
    /// `source` accepts deferring `block`'s work owed to `cause`: it replaces the pair's row.
    DeferralAccept {
        block: BlockId,
        cause: BlockId,
        source: crate::plan::AcceptedDeferral,
    },
    /// A TRANSITION at `at` made the suspect pair (`block`, `cause`) gone: the pair's row, if
    /// any, keeps its first clear.
    DeferralClear {
        block: BlockId,
        cause: BlockId,
        at: Location,
    },
    /// Carried record `carried` (kind REDACTION_CARRIED), at `loc`, of source request `request`:
    /// each span it names, with its `held` flag. Every span gets a `redaction_spans` row with
    /// the record, its source request and its flag where no apply holds the frame; only its
    /// `held: false` spans (and their objects) mask, with the record as their proof. A later
    /// apply that covers a span takes its row over.
    RedactionCarried {
        carried: Hash,
        request: Hash,
        loc: Location,
        spans: Vec<(RedactedSpan, bool)>,
    },
}

/// One frame payload a request removes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RedactedSpan {
    pub loc: Location,
    pub kind: u8,
    pub hash: Hash,
    pub len: u32,
    pub residue: Option<Hash>,
}

/// One frame of the active mask: the span, and the apply record and request that authorize it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveSpan {
    pub span: RedactedSpan,
    pub apply: Hash,
    pub request: Hash,
}

/// One object of the active mask: its request, the apply record and that record's location, and
/// its residue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveObject {
    pub request: Hash,
    pub apply: Hash,
    pub at: Location,
    pub residue: Option<Hash>,
}

/// The index of a store: its database, and the overlay of a prepared move that every query of
/// this handle reads under, if any ([`Index::with_overlay`]). A handle with an overlay shares
/// the database of the handle it was made from and writes nothing.
pub struct Index {
    core: Arc<IndexCore>,
    /// The move overlay every query reads under ([`IndexOverlay`]); none for a store's own
    /// index and every plain reader's.
    overlay: Option<Arc<IndexOverlay>>,
}

/// The index's database and the state every handle of it shares.
struct IndexCore {
    db: Database,
    /// The cache-metrics gate: held across each sample of the page cache's statistics
    /// ([`Index::cache_bytes`]) and across each write transaction, from before it begins until
    /// its commit, abort or drop has ended ([`Index::begin_write`]). redb publishes a write's
    /// cache hit before its total, so a sample that met a write part way could read more hits
    /// than writes and subtract past zero. Reads take no gate.
    metrics: Mutex<()>,
    /// Test hook: what the gate tells a test ([`GateEvent`]); none in normal execution.
    #[cfg(test)]
    probe: Mutex<Option<Probe>>,
    /// Whether the active redaction mask may hold a row: false only while it is empty, so the
    /// reads of a store with no applied redaction never open its tables.
    redacted: AtomicBool,
    /// The read transactions this index began (a test hook; [`Index::read_transactions`]).
    reads: AtomicU64,
    /// The file to overwrite with zeros once the database is closed (`erase_on_close`).
    /// Declared after `db`, so the database is closed, and has written all it writes, first.
    eraser: Eraser,
}

/// A write transaction of the index, with the cache-metrics gate held ([`IndexCore::metrics`]).
/// The transaction is declared first, so it drops, and aborts, before the gate goes.
struct IndexWrite<'a> {
    txn: redb::WriteTransaction,
    _gate: MutexGuard<'a, ()>,
    #[cfg(test)]
    probe: Option<Probe>,
}

impl std::ops::Deref for IndexWrite<'_> {
    type Target = redb::WriteTransaction;
    fn deref(&self) -> &redb::WriteTransaction {
        &self.txn
    }
}

impl std::ops::DerefMut for IndexWrite<'_> {
    fn deref_mut(&mut self) -> &mut redb::WriteTransaction {
        &mut self.txn
    }
}

/// What the cache-metrics gate tells a test hook ([`Index::set_gate_probe_for_tests`]).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GateEvent {
    /// A taker found the gate held, and waits for it (told before it waits, never while it
    /// holds the gate).
    Contended,
    /// A write transaction has written its rows and is about to commit.
    Dirty,
    /// That commit has ended; the gate is still held.
    Committed,
}

#[cfg(test)]
type Probe = Arc<dyn Fn(GateEvent) + Send + Sync>;

impl IndexCore {
    /// Takes the cache-metrics gate. A poisoned gate is taken as it is: it guards no data.
    fn metrics_gate(&self) -> MutexGuard<'_, ()> {
        #[cfg(test)]
        {
            let probe = self.probe.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(p) = probe {
                match self.metrics.try_lock() {
                    Ok(g) => return g,
                    Err(std::sync::TryLockError::Poisoned(e)) => return e.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => p(GateEvent::Contended),
                }
            }
        }
        self.metrics.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// An index file that a removal replaced (D-6H0ZX), to overwrite with zeros once the database
/// is closed: an open handle on it, the second name that keeps it reachable until then
/// (`index.redb.erase`), and the path it had. Its drop zeroes and syncs the file and then
/// unlinks the second name, so no removed text that the index held, such as a drawing, outlives
/// the removal in free disk space. A kill before that leaves the second name, and the next open
/// zeroes and removes it.
#[derive(Default)]
struct Eraser(std::sync::Mutex<Option<Doomed>>);

/// The file an [`Eraser`] zeroes.
struct Doomed {
    file: std::fs::File,
    kept: std::path::PathBuf,
    /// The file's identity: `kept` is unlinked only while it still names this file.
    id: crate::fileid::FileId,
    former: std::path::PathBuf,
}

/// A zeroing that failed: the file's former path, the name that still keeps it, and the error.
struct EraseFailed {
    former: std::path::PathBuf,
    kept: std::path::PathBuf,
    error: std::io::Error,
}

impl EraseFailed {
    /// The one line the store logs for it (ruling task-7 item 2): a late zeroing has no caller
    /// to tell.
    fn line(&self) -> String {
        format!(
            "rdy: the replaced index file {} was not zeroed ({}); it is kept as {}, and the next open zeroes it",
            self.former.display(),
            self.error,
            self.kept.display()
        )
    }
}

impl Eraser {
    /// Zeroes and syncs the file now, if one is set, then unlinks its second name. A failed
    /// zeroing keeps the name, so the next open zeroes the file. The name is unlinked only while
    /// it still names this file: a reader can outlive its store, and an open in between zeroes
    /// and removes the name, which a later removal can then take for its own old index
    /// (ruling task-7 Round 3, N1). A name that names another file is left, and logged.
    fn erase(&self) -> Result<(), EraseFailed> {
        let taken = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(d) = taken else {
            return Ok(());
        };
        let failed = |error| EraseFailed {
            former: d.former.clone(),
            kept: d.kept.clone(),
            error,
        };
        crate::fsutil::zero_open_file(&d.file, &d.former).map_err(failed)?;
        match crate::fileid::FileId::lstat(&d.kept) {
            Ok(id) if id == d.id => match std::fs::remove_file(&d.kept) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(failed(e)),
                _ => {}
            },
            // an open removed the name after it zeroed the file: nothing is left to unlink
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Ok(_) => {
                crate::notice(&format!(
                    "rdy: {} no longer names the replaced index file {}, so it was left as it is",
                    d.kept.display(),
                    d.former.display()
                ));
                return Ok(());
            }
            Err(e) => {
                crate::notice(&format!(
                    "rdy: {} could not be checked ({e}), so it was left as it is; the replaced index file {} is zeroed",
                    d.kept.display(),
                    d.former.display()
                ));
                return Ok(());
            }
        }
        if let Some(dir) = d.kept.parent() {
            // the zeros are synced: a lost unlink only leaves a zeroed file for the next open
            let _ = crate::fsutil::sync_dir(dir);
        }
        Ok(())
    }
}

impl Drop for Eraser {
    fn drop(&mut self) {
        // a reader that outlived the removal closed the index last: nothing can be told of an
        // error here, so the store logs it with the file's former path (ruling task-7 item 2)
        if let Err(e) = self.erase() {
            crate::notice(&e.line());
        }
    }
}

/// The suffix of the second name that keeps a replaced index file until it is zeroed:
/// `index.redb.erase`, then `index.redb.erase-<n>` while that one is taken.
pub(crate) const ERASE_SUFFIX: &str = ".erase";

/// Whether `name` is a second name [`Index::erase_on_close`] gives an index file `index`.
pub(crate) fn is_erase_name(index: &str, name: &str) -> bool {
    name.strip_prefix(index)
        .and_then(|rest| rest.strip_prefix(ERASE_SUFFIX))
        .is_some_and(|n| {
            n.is_empty()
                || n.strip_prefix('-')
                    .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// An index opened with its integrity checked (see `Index::open_checked`).
pub struct CheckedIndex {
    pub index: Index,
    /// `check_integrity` found nothing to repair.
    pub clean: bool,
    /// redb fired its repair callback while opening the file (it was not closed cleanly).
    pub repaired_at_open: bool,
}

/// What [`Index::open_checked_or_outdated`] found.
pub(crate) enum Checked {
    Index(CheckedIndex),
    /// A clean index an earlier rdy wrote that lacks a table this rdy reads; the text says which,
    /// and its acknowledged boundary (`indexed_upto`, as [`Index::acknowledged`] gives it) that
    /// the open keeps as the log's floor until the replacement.
    Outdated(&'static str, Option<Location>),
}

/// Every table of an index by name, each with its rows in key order (a test hook:
/// `StoreReader::index_tables_for_tests`).
#[doc(hidden)]
pub type IndexTables = BTreeMap<String, Vec<(Vec<u8>, Vec<u8>)>>;

/// Every table of an index as raw keys and values, for comparing two indexes (fsck2). `meta` and
/// `diagrams` are left out: `meta` records how far the index has read, and `diagrams` holds
/// drawings, which a rebuild starts empty.
#[doc(hidden)]
#[derive(Debug, PartialEq, Eq)]
pub struct IndexDump {
    pub objects: BTreeMap<Vec<u8>, Vec<u8>>,
    pub typed: BTreeMap<Vec<u8>, Vec<u8>>,
    pub producers: BTreeMap<Vec<u8>, Vec<u8>>,
    pub refs: BTreeMap<Vec<u8>, Vec<u8>>,
    pub view_ops: BTreeMap<Vec<u8>, Vec<u8>>,
    pub landed: BTreeMap<Vec<u8>, Vec<u8>>,
    pub landing_carries: BTreeMap<Vec<u8>, Vec<u8>>,
    pub replays: BTreeMap<Vec<u8>, Vec<u8>>,
    pub carriers: BTreeMap<Vec<u8>, Vec<u8>>,
    pub deleters: BTreeMap<Vec<u8>, Vec<u8>>,
    pub open_tensions: BTreeMap<Vec<u8>, Vec<u8>>,
    pub open_suspects: BTreeMap<Vec<u8>, Vec<u8>>,
    pub open_proposals: BTreeMap<Vec<u8>, Vec<u8>>,
    pub redaction_carriers: BTreeMap<Vec<u8>, Vec<u8>>,
    pub redaction_items: BTreeMap<Vec<u8>, Vec<u8>>,
    pub redaction_objects: BTreeMap<Vec<u8>, Vec<u8>>,
    pub redaction_applied: BTreeMap<Vec<u8>, Vec<u8>>,
    pub redaction_active: BTreeMap<Vec<u8>, Vec<u8>>,
    pub redaction_spans: BTreeMap<Vec<u8>, Vec<u8>>,
    pub redaction_carried_at: BTreeMap<Vec<u8>, Vec<u8>>,
    pub signatures: BTreeMap<Vec<u8>, Vec<u8>>,
    pub plan_seals: BTreeMap<Vec<u8>, Vec<u8>>,
    pub plan_decisions: BTreeMap<Vec<u8>, Vec<u8>>,
    pub plan_deferrals: BTreeMap<Vec<u8>, Vec<u8>>,
    pub plan_proposals: BTreeMap<Vec<u8>, Vec<u8>>,
    pub assessment_proposals: BTreeMap<Vec<u8>, Vec<u8>>,
    pub dispute_landings: BTreeMap<Vec<u8>, Vec<u8>>,
    pub dispute_resolutions: BTreeMap<Vec<u8>, Vec<u8>>,
    pub holder_counts: BTreeMap<Vec<u8>, Vec<u8>>,
    pub landing_depths: BTreeMap<Vec<u8>, Vec<u8>>,
    pub landing_waits: BTreeMap<Vec<u8>, Vec<u8>>,
    pub snapshot_deltas: BTreeMap<Vec<u8>, Vec<u8>>,
    /// The `meta` value of the first briefed change's location, if any.
    pub first_briefed_change: Option<Vec<u8>>,
}

fn dump_table(
    r: &impl ReadTables,
    def: TableDefinition<&'static [u8], &'static [u8]>,
) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, StoreError> {
    let t = r.table(def).map_err(db)?;
    let mut out = BTreeMap::new();
    for item in t.iter().map_err(db)? {
        let (k, v) = item.map_err(db)?;
        out.insert(k.value().to_vec(), v.value().to_vec());
    }
    Ok(out)
}

/// The `typed` table's key: the hash's 32 bytes, then the kind byte.
fn typed_key(kind: u8, h: &Hash) -> [u8; 33] {
    let mut key = [0u8; 33];
    key[..32].copy_from_slice(&h.0);
    key[32] = kind;
    key
}

/// The key prefix of `name` in a name-then-hash table (`view_ops`, `deleters`): its UTF-8 bytes,
/// then a 0x00 byte.
fn name_prefix(name: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(name.len() + 33);
    key.extend_from_slice(name.as_bytes());
    key.push(0);
    key
}

/// The hashes keyed under `name` in a name-then-hash table, in ascending hash order.
fn hashes_under(
    t: &ViewTable<&'static [u8], &'static [u8]>,
    name: &str,
    what: &str,
) -> Result<Vec<Hash>, StoreError> {
    let prefix = name_prefix(name);
    let mut out = vec![];
    for item in t.range(&prefix[..]..).map_err(db)? {
        let (k, _) = item.map_err(db)?;
        let key = k.value();
        if !key.starts_with(&prefix) {
            break;
        }
        // a longer name that starts with `name` and a 0x00 byte sorts among these keys; only a
        // key of exactly prefix + hash is one of `name`'s
        if key.len() == prefix.len() + 32 {
            out.push(hash_from(&key[prefix.len()..], what)?);
        }
    }
    Ok(out)
}

/// The `signatures` table's key: the subject's 32 bytes, then the signature's.
fn signature_key(subject: &Hash, signature: &Hash) -> [u8; 64] {
    let mut key = [0u8; 64];
    key[..32].copy_from_slice(&subject.0);
    key[32..].copy_from_slice(&signature.0);
    key
}

/// The subject and signature of a `signatures` key; any other length is damage.
fn signature_from(key: &[u8]) -> Result<(Hash, Hash), StoreError> {
    if key.len() != 64 {
        return Err(StoreError::Decode(format!(
            "signature entry is {} bytes, expected 64",
            key.len()
        )));
    }
    Ok((
        hash_from(&key[..32], "signature entry")?,
        hash_from(&key[32..], "signature entry")?,
    ))
}

/// A plan table value: a hash, then a location (`loc_key`).
fn hash_at_value(h: &Hash, at: &Location) -> [u8; 44] {
    let mut v = [0u8; 44];
    v[..32].copy_from_slice(&h.0);
    v[32..].copy_from_slice(&loc_key(at));
    v
}

/// The hash and location of a plan table value; any other length is damage.
fn hash_at_from(v: &[u8], what: &str) -> Result<(Hash, Location), StoreError> {
    if v.len() != 44 {
        return Err(StoreError::Decode(format!(
            "{what} is {} bytes, expected 44",
            v.len()
        )));
    }
    Ok((hash_from(&v[..32], what)?, loc_from(&v[32..], what)?))
}

/// The `assessment_proposals` key of an assessment of `version` at `at`: the version's hash,
/// then the location (`loc_key`), so a version's rows sort in log order.
fn version_at_key(version: &Hash, at: &Location) -> [u8; 44] {
    hash_at_value(version, at)
}

/// The `plan_deferrals` key of (`block`, `cause`): the block id, a 0x00 byte, the cause id.
fn pair_key(block: &BlockId, cause: &BlockId) -> Vec<u8> {
    let mut key = name_prefix(block.as_str());
    key.extend_from_slice(cause.as_str().as_bytes());
    key
}

/// The pair of a `plan_deferrals` key.
fn pair_from(key: &[u8]) -> Result<(BlockId, BlockId), StoreError> {
    let bad = || StoreError::Decode("plan deferral entry holds a damaged pair".into());
    let at = key.iter().position(|b| *b == 0).ok_or_else(bad)?;
    let id = |b: &[u8]| {
        std::str::from_utf8(b)
            .ok()
            .and_then(|s| BlockId::from_string(s.to_string()))
            .ok_or_else(bad)
    };
    Ok((id(&key[..at])?, id(&key[at + 1..])?))
}

/// A deferral row as stored.
fn deferral_from(v: &[u8]) -> Result<crate::plan::DeferralRow, StoreError> {
    postcard::from_bytes(v)
        .map_err(|_| StoreError::Decode("plan deferral entry does not decode".into()))
}

/// A frame location as a key: the segment (u32) then the offset (u64), big-endian, so keys sort
/// in log order.
fn loc_key(loc: &Location) -> [u8; 12] {
    let mut key = [0u8; 12];
    key[..4].copy_from_slice(&loc.segment.to_be_bytes());
    key[4..].copy_from_slice(&loc.offset.to_be_bytes());
    key
}

fn loc_from(bytes: &[u8], what: &str) -> Result<Location, StoreError> {
    let bad = || StoreError::Decode(format!("{what} holds a damaged frame location"));
    let segment = u32::from_be_bytes(
        bytes
            .get(..4)
            .ok_or_else(bad)?
            .try_into()
            .map_err(|_| bad())?,
    );
    let offset = u64::from_be_bytes(
        bytes
            .get(4..12)
            .ok_or_else(bad)?
            .try_into()
            .map_err(|_| bad())?,
    );
    Ok(Location { segment, offset })
}

/// A residue hash as a value suffix: nothing for none.
fn residue_bytes(r: &Option<Hash>) -> &[u8] {
    match r {
        Some(h) => &h.0,
        None => &[],
    }
}

fn residue_from(bytes: &[u8], what: &str) -> Result<Option<Hash>, StoreError> {
    match bytes.len() {
        0 => Ok(None),
        _ => hash_from(bytes, what).map(Some),
    }
}

/// A span's value in `redaction_items` and the tail of one in `redaction_spans`: kind, hash,
/// length, residue.
fn span_value(span: &RedactedSpan) -> Vec<u8> {
    let mut v = Vec::with_capacity(1 + 32 + 4 + 32);
    v.push(span.kind);
    v.extend_from_slice(&span.hash.0);
    v.extend_from_slice(&span.len.to_le_bytes());
    v.extend_from_slice(residue_bytes(&span.residue));
    v
}

fn span_from(loc: Location, v: &[u8], what: &str) -> Result<RedactedSpan, StoreError> {
    if v.len() < 37 {
        return Err(StoreError::Decode(format!("{what} is {} bytes", v.len())));
    }
    Ok(RedactedSpan {
        loc,
        kind: v[0],
        hash: hash_from(&v[1..33], what)?,
        len: u32::from_le_bytes(v[33..37].try_into().expect("four bytes")),
        residue: residue_from(&v[37..], what)?,
    })
}

fn active_object_from(v: &[u8]) -> Result<ActiveObject, StoreError> {
    let what = "redaction mask entry";
    if v.len() < 76 {
        return Err(StoreError::Decode(format!("{what} is {} bytes", v.len())));
    }
    Ok(ActiveObject {
        request: hash_from(&v[..32], what)?,
        apply: hash_from(&v[32..64], what)?,
        at: loc_from(&v[64..76], what)?,
        residue: residue_from(&v[76..], what)?,
    })
}

/// The `held` byte that ends a carried record's row in `redaction_spans`.
fn held_byte(held: bool) -> u8 {
    u8::from(held)
}

/// One row of `redaction_spans`: the span with its proof, and for a carried record's row its
/// `held` flag (None for an apply's row).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SpanRow {
    pub(crate) active: ActiveSpan,
    pub(crate) held: Option<bool>,
}

impl SpanRow {
    /// Whether the row masks its frame: an apply's row, or a carried `held: false` one.
    pub(crate) fn masks(&self) -> bool {
        self.held != Some(true)
    }
}

/// A row of `redaction_spans`: an apply's is 101 or 133 bytes (with no residue, or with one); a
/// carried record's has one more, its `held` byte.
fn span_row_from(loc: Location, v: &[u8]) -> Result<SpanRow, StoreError> {
    let what = "redaction span entry";
    let (body, held) = match v.len() {
        101 | 133 => (v, None),
        102 | 134 => {
            let (body, last) = v.split_at(v.len() - 1);
            let held = match last[0] {
                0 => false,
                1 => true,
                b => return Err(StoreError::Decode(format!("{what} has held byte {b}"))),
            };
            (body, Some(held))
        }
        n => return Err(StoreError::Decode(format!("{what} is {n} bytes"))),
    };
    Ok(SpanRow {
        active: ActiveSpan {
            apply: hash_from(&body[..32], what)?,
            request: hash_from(&body[32..64], what)?,
            span: span_from(loc, &body[64..], what)?,
        },
        held,
    })
}

/// The key of an object item of `request` in `redaction_items`.
fn item_object_key(request: &Hash, kind: u8, h: &Hash) -> [u8; 66] {
    let mut key = [0u8; 66];
    key[..32].copy_from_slice(&request.0);
    key[32] = 0;
    key[33] = kind;
    key[34..].copy_from_slice(&h.0);
    key
}

/// The key of a span item of `request` in `redaction_items`.
fn item_span_key(request: &Hash, loc: &Location) -> [u8; 45] {
    let mut key = [0u8; 45];
    key[..32].copy_from_slice(&request.0);
    key[32] = 1;
    key[33..].copy_from_slice(&loc_key(loc));
    key
}

/// The prefix of `request`'s items of one class (0 objects, 1 spans) in `redaction_items`.
fn item_prefix(request: &Hash, class: u8) -> [u8; 33] {
    let mut key = [0u8; 33];
    key[..32].copy_from_slice(&request.0);
    key[32] = class;
    key
}

fn enc(loc: &Location) -> Vec<u8> {
    postcard::to_allocvec(loc).expect("encode location")
}

fn dec(bytes: &[u8]) -> Result<Location, StoreError> {
    postcard::from_bytes(bytes).map_err(|e| StoreError::Decode(e.to_string()))
}

/// A 32-byte hash stored as an index value; anything else is damage, reported as a decode error.
pub(crate) fn hash_from(bytes: &[u8], what: &str) -> Result<Hash, StoreError> {
    <[u8; 32]>::try_from(bytes).map(Hash).map_err(|_| {
        StoreError::Decode(format!(
            "{what} is {} bytes, expected a 32-byte hash",
            bytes.len()
        ))
    })
}

/// A redb open error: `HeldByReader(path)` when another live `Database` (in this process, e.g. a
/// reader that outlived its store, or another one) holds the file's lock, which is not damage;
/// anything else is `Db`.
fn open_error(path: &Path, e: redb::DatabaseError) -> StoreError {
    match e {
        redb::DatabaseError::DatabaseAlreadyOpen => StoreError::HeldByReader(path.to_path_buf()),
        e => db(e),
    }
}

/// Refuses with `HeldByReader(path)` when another live database in this process holds the index
/// file at `path` (a reader that outlived its store), before a caller copies or writes anything.
/// The index database takes an exclusive advisory lock on its file, so a try-lock on a new handle
/// finds it held; the probe opens the file for reading, writes nothing and releases the lock at
/// once. A missing or unreadable file is no reader's, and the open that follows judges it.
pub(crate) fn check_not_held(path: &Path) -> Result<(), StoreError> {
    let Ok(file) = std::fs::File::open(path) else {
        return Ok(());
    };
    match file.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => Err(StoreError::HeldByReader(path.to_path_buf())),
        _ => Ok(()),
    }
}

/// The raw rows of the seven redaction tables: carriers, items, objects, applied, active, spans,
/// carried places.
pub(crate) type RedactionRows = [BTreeMap<Vec<u8>, Vec<u8>>; 7];

/// The landing depth rows of one apply: indexes landing `landing` with `prev`. It
/// gets its depth when `prev` has one (or it has no `prev`), else it waits for `prev`. A
/// landing that gets its depth gives the landings that wait for it theirs, and so on down every
/// chain that waited. A landing with a depth already keeps it (a later frame of the same
/// landing names the same `prev`).
fn fold_depth(
    rows: &mut impl TableRows,
    landing: &Hash,
    prev: Option<&Hash>,
) -> Result<(), StoreError> {
    if landing_depth(rows, landing)?.is_some() {
        return Ok(());
    }
    let below = match prev {
        None => 0,
        Some(p) => match landing_depth(rows, p)? {
            Some(d) => d,
            None => {
                let mut key = [0u8; 64];
                key[..32].copy_from_slice(&p.0);
                key[32..].copy_from_slice(&landing.0);
                rows.set(Tbl::LandingWaits, &key[..], &[][..])?;
                return Ok(());
            }
        },
    };
    // iterative: a chain that waited may be as long as the log
    let mut todo = vec![(*landing, below.saturating_add(1))];
    while let Some((l, d)) = todo.pop() {
        rows.set(Tbl::LandingDepths, &l.0[..], &d.to_le_bytes()[..])?;
        // every wait key is `prev` (32 bytes) || landing (32 bytes): the keys under `l` sort
        // before `l` followed by 33 bytes 0xFF
        let mut hi = [0xFFu8; 65];
        hi[..32].copy_from_slice(&l.0);
        let waiting = rows.range(Tbl::LandingWaits, &l.0[..], &hi[..])?;
        for (key, _) in waiting {
            rows.remove(Tbl::LandingWaits, &key[..])?;
            let child = hash_from(&key[32..], "landing wait entry")?;
            if landing_depth(rows, &child)?.is_none() {
                todo.push((child, d.saturating_add(1)));
            }
        }
    }
    Ok(())
}

fn landing_depth(rows: &mut impl TableRows, landing: &Hash) -> Result<Option<u64>, StoreError> {
    rows.get(Tbl::LandingDepths, &landing.0[..])?
        .map(|v| u64_from(&v))
        .transpose()
}

/// A request's rows: its carrier (the first request logged for a carrier keeps it), its
/// objects both ways, and its spans.
fn redaction_request(
    rows: &mut impl TableRows,
    request: &Hash,
    carrier: &Hash,
    objects: &[(u8, Hash, Option<Hash>)],
    spans: &[RedactedSpan],
) -> Result<(), StoreError> {
    if rows.get(Tbl::RedactionCarriers, &carrier.0[..])?.is_none() {
        rows.set(Tbl::RedactionCarriers, &carrier.0[..], &request.0[..])?;
    }
    for (kind, h, residue) in objects {
        rows.set(
            Tbl::RedactionItems,
            &item_object_key(request, *kind, h)[..],
            residue_bytes(residue),
        )?;
        let mut key = Vec::with_capacity(65);
        key.extend_from_slice(&typed_key(*kind, h));
        key.extend_from_slice(&request.0);
        rows.set(Tbl::RedactionObjects, &key[..], &[][..])?;
    }
    for span in spans {
        rows.set(
            Tbl::RedactionItems,
            &item_span_key(request, &span.loc)[..],
            &span_value(span)[..],
        )?;
    }
    Ok(())
}

/// An apply's rows: the request's objects and spans enter the active mask, where an earlier
/// apply keeps what it holds. A second apply of a request changes nothing; an apply of a
/// request the log does not hold before it is `RedactionCorrupt` at the apply. Marks
/// `effects.masks` once the mask holds a row of it.
fn redaction_apply(
    rows: &mut impl TableRows,
    effects: &mut Effects,
    apply: &Hash,
    request: &Hash,
    loc: &Location,
) -> Result<(), StoreError> {
    if rows.get(Tbl::RedactionApplied, &request.0[..])?.is_some() {
        return Ok(());
    }
    let mut objects = vec![];
    let (lo, mid, hi) = (
        item_prefix(request, 0),
        item_prefix(request, 1),
        item_prefix(request, 2),
    );
    for (k, v) in rows.range(Tbl::RedactionItems, &lo[..], &mid[..])? {
        objects.push((
            k[33],
            hash_from(&k[34..], "redaction item")?,
            residue_from(&v, "redaction item")?,
        ));
    }
    let mut spans = vec![];
    for (k, v) in rows.range(Tbl::RedactionItems, &mid[..], &hi[..])? {
        let at = loc_from(&k[33..], "redaction item")?;
        spans.push(span_from(at, &v, "redaction item")?);
    }
    if objects.is_empty() && spans.is_empty() {
        return Err(StoreError::RedactionCorrupt {
            segment: loc.segment,
            offset: loc.offset,
        });
    }
    let mut a = Vec::with_capacity(44);
    a.extend_from_slice(&apply.0);
    a.extend_from_slice(&loc_key(loc));
    rows.set(Tbl::RedactionApplied, &request.0[..], &a[..])?;
    effects.masks = true;
    for (kind, h, residue) in objects {
        let key = typed_key(kind, &h);
        let held = rows.get(Tbl::RedactionActive, &key[..])?;
        let mut residue = residue;
        if let Some(v) = held {
            let row = active_object_from(&v)?;
            if is_apply_row(rows, &row.request, &row.apply)? {
                continue;
            }
            // a carried record's row has the residue that reads the object; the apply takes
            // the row over (it covers the object) but lists no span of it when the frame
            // was removed before, so the residue stays
            residue = residue.or(row.residue);
        }
        let mut v = Vec::with_capacity(108);
        v.extend_from_slice(&request.0);
        v.extend_from_slice(&a);
        v.extend_from_slice(residue_bytes(&residue));
        rows.set(Tbl::RedactionActive, &key[..], &v[..])?;
    }
    for span in spans {
        let key = loc_key(&span.loc);
        let held = rows.get(Tbl::RedactionSpans, &key[..])?;
        if let Some(v) = held
            && span_row_from(span.loc, &v)?.held.is_none()
        {
            // an earlier apply keeps the frame
            continue;
        }
        let mut v = Vec::with_capacity(64 + 69);
        v.extend_from_slice(&apply.0);
        v.extend_from_slice(&request.0);
        v.extend_from_slice(&span_value(&span));
        rows.set(Tbl::RedactionSpans, &key[..], &v[..])?;
    }
    Ok(())
}

/// Whether a mask row of `request` and `apply` is an apply's: `redaction_applied` names that
/// apply for that request. Any other row is a carried record's.
fn is_apply_row(
    rows: &mut impl TableRows,
    request: &Hash,
    apply: &Hash,
) -> Result<bool, StoreError> {
    Ok(rows
        .get(Tbl::RedactionApplied, &request.0[..])?
        .is_some_and(|v| v.get(..32) == Some(&apply.0[..])))
}

/// A carried record's rows. Every span gets a `redaction_spans` row with the record, its
/// source request and its `held` flag where no row holds the frame yet; a `held: false` span
/// also takes over a `held: true` row (it accounts for the zeros the earlier record holds).
/// An apply's row, and an earlier `held: false` row, keep the frame. Only a `held: false`
/// span's object enters the active mask, where no row holds it yet; it marks `effects.masks`.
fn redaction_carried(
    rows: &mut impl TableRows,
    effects: &mut Effects,
    carried: &Hash,
    request: &Hash,
    loc: &Location,
    spans: &[(RedactedSpan, bool)],
) -> Result<(), StoreError> {
    rows.set(Tbl::RedactionCarriedAt, &loc_key(loc)[..], &carried.0[..])?;
    for (span, held) in spans {
        let key = loc_key(&span.loc);
        let row = rows
            .get(Tbl::RedactionSpans, &key[..])?
            .map(|v| span_row_from(span.loc, &v))
            .transpose()?;
        let take = match row {
            None => true,
            Some(r) => !*held && r.held == Some(true),
        };
        if take {
            let mut v = Vec::with_capacity(64 + 69 + 1);
            v.extend_from_slice(&carried.0);
            v.extend_from_slice(&request.0);
            v.extend_from_slice(&span_value(span));
            v.push(held_byte(*held));
            rows.set(Tbl::RedactionSpans, &key[..], &v[..])?;
        }
        if *held {
            continue;
        }
        effects.masks = true;
        let key = typed_key(span.kind, &span.hash);
        if rows.get(Tbl::RedactionActive, &key[..])?.is_none() {
            let mut v = Vec::with_capacity(108);
            v.extend_from_slice(&request.0);
            v.extend_from_slice(&carried.0);
            v.extend_from_slice(&loc_key(loc));
            v.extend_from_slice(residue_bytes(&span.residue));
            rows.set(Tbl::RedactionActive, &key[..], &v[..])?;
        }
    }
    Ok(())
}

/// The apply computation's rows over a write transaction: each table opened once, on first
/// use, and each change written to it at once.
struct WriteRows<'t> {
    w: &'t redb::WriteTransaction,
    bytes: BTreeMap<Tbl, redb::Table<'t, &'static [u8], &'static [u8]>>,
    texts: BTreeMap<Tbl, redb::Table<'t, &'static str, &'static [u8]>>,
}

impl<'t> WriteRows<'t> {
    fn new(w: &'t redb::WriteTransaction) -> WriteRows<'t> {
        WriteRows {
            w,
            bytes: BTreeMap::new(),
            texts: BTreeMap::new(),
        }
    }

    fn bytes(
        &mut self,
        t: Tbl,
        def: TableDefinition<'static, &'static [u8], &'static [u8]>,
    ) -> Result<&mut redb::Table<'t, &'static [u8], &'static [u8]>, StoreError> {
        Ok(match self.bytes.entry(t) {
            std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(self.w.open_table(def).map_err(db)?)
            }
        })
    }

    fn texts(
        &mut self,
        t: Tbl,
        def: TableDefinition<'static, &'static str, &'static [u8]>,
    ) -> Result<&mut redb::Table<'t, &'static str, &'static [u8]>, StoreError> {
        Ok(match self.texts.entry(t) {
            std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(self.w.open_table(def).map_err(db)?)
            }
        })
    }
}

impl TableSource for WriteRows<'_> {
    fn get(&mut self, t: Tbl, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(match t.def() {
            Def::Bytes(def) => self
                .bytes(t, def)?
                .get(key)
                .map_err(db)?
                .map(|v| v.value().to_vec()),
            Def::Text(def) => self
                .texts(t, def)?
                .get(text_key(key)?)
                .map_err(db)?
                .map(|v| v.value().to_vec()),
        })
    }

    fn range(&mut self, t: Tbl, lo: &[u8], hi: &[u8]) -> Result<stage::Rows, StoreError> {
        let mut out = vec![];
        match t.def() {
            Def::Bytes(def) => {
                for item in self.bytes(t, def)?.range(lo..hi).map_err(db)? {
                    let (k, v) = item.map_err(db)?;
                    out.push((k.value().to_vec(), v.value().to_vec()));
                }
            }
            Def::Text(def) => {
                let (lo, hi) = (text_key(lo)?, text_key(hi)?);
                for item in self.texts(t, def)?.range(lo..hi).map_err(db)? {
                    let (k, v) = item.map_err(db)?;
                    out.push((k.value().as_bytes().to_vec(), v.value().to_vec()));
                }
            }
        }
        Ok(out)
    }

    fn len(&mut self, t: Tbl) -> Result<u64, StoreError> {
        match t.def() {
            Def::Bytes(def) => self.bytes(t, def)?.len().map_err(db),
            Def::Text(def) => self.texts(t, def)?.len().map_err(db),
        }
    }
}

impl TableRows for WriteRows<'_> {
    fn set(&mut self, t: Tbl, key: &[u8], value: &[u8]) -> Result<bool, StoreError> {
        Ok(match t.def() {
            Def::Bytes(def) => self
                .bytes(t, def)?
                .insert(key, value)
                .map_err(db)?
                .is_some(),
            Def::Text(def) => self
                .texts(t, def)?
                .insert(text_key(key)?, value)
                .map_err(db)?
                .is_some(),
        })
    }

    fn remove(&mut self, t: Tbl, key: &[u8]) -> Result<(), StoreError> {
        match t.def() {
            Def::Bytes(def) => {
                self.bytes(t, def)?.remove(key).map_err(db)?;
            }
            Def::Text(def) => {
                self.texts(t, def)?.remove(text_key(key)?).map_err(db)?;
            }
        }
        Ok(())
    }

    fn clear(&mut self, t: Tbl) -> Result<(), StoreError> {
        match t.def() {
            Def::Bytes(def) => self.bytes(t, def)?.retain(|_, _| false).map_err(db),
            Def::Text(def) => self.texts(t, def)?.retain(|_, _| false).map_err(db),
        }
    }
}

/// Why an index an earlier rdy wrote cannot serve this rdy: it holds objects but lacks a table
/// this rdy reads, so the table's rows would read as absent data. None when the index has every
/// such table or holds no objects. Such an index is not damaged: the open replaces it with one
/// rebuilt from the log (D-WWAK7: the derived layer is rebuilt).
fn missing_table(names: &[String]) -> Option<&'static str> {
    let has = |name: &str| names.iter().any(|n| n == name);
    // an index that holds objects but no signature table cannot say a subject is unsigned:
    // it is refused, and the open replaces it with one rebuilt from the log
    if has(OBJECTS.name()) && !has(SIGNATURES.name()) {
        return Some("the index has no signatures table; it is rebuilt from the log");
    }
    // likewise for the plan tables: no seal or deferral is ever read as absent
    if has(OBJECTS.name())
        && [
            &PLAN_SEALS,
            &PLAN_DECISIONS,
            &PLAN_DEFERRALS,
            &PLAN_PROPOSALS,
        ]
        .iter()
        .any(|t| !has(t.name()))
    {
        return Some("the index has no plan tables; it is rebuilt from the log");
    }
    // likewise for the assessment table: no assessment, and no first briefed change, is ever
    // read as absent
    if has(OBJECTS.name()) && !has(ASSESSMENT_PROPOSALS.name()) {
        return Some("the index has no assessment table; it is rebuilt from the log");
    }
    // likewise for the dispute tables: no dispute, and no resolution, is ever read as absent
    if has(OBJECTS.name())
        && [&DISPUTE_LANDINGS, &DISPUTE_RESOLUTIONS]
            .iter()
            .any(|t| !has(t.name()))
    {
        return Some("the index has no dispute tables; it is rebuilt from the log");
    }
    // likewise for the capacity counts and the landing depths (TASK-2340): a count is never
    // read as zero for objects the index already holds
    if has(OBJECTS.name())
        && [&HOLDER_COUNTS, &LANDING_DEPTHS, &LANDING_WAITS]
            .iter()
            .any(|t| !has(t.name()))
    {
        return Some("the index has no capacity counts; it is rebuilt from the log");
    }
    // likewise for the snapshot delta table: no landing's delta is ever read as absent
    if has(OBJECTS.name()) && !has(SNAPSHOT_DELTAS.name()) {
        return Some("the index has no snapshot delta table; it is rebuilt from the log");
    }
    None
}

/// Why an index an earlier rdy wrote cannot serve this rdy's landed reads: it has applied a write
/// and its [`LANDED`] rows follow another rule ([`LANDED_REVISION_KEY`]). None for an index with
/// this rule's revision, and for one that has applied no write.
fn landed_rule_outdated(
    r: &redb::ReadTransaction,
    names: &[String],
) -> Result<Option<&'static str>, StoreError> {
    if !names.iter().any(|n| n == META.name()) {
        return Ok(None);
    }
    let meta = r.open_table(META).map_err(db)?;
    if meta.get("indexed_upto").map_err(db)?.is_none() {
        return Ok(None);
    }
    let current = meta
        .get(LANDED_REVISION_KEY)
        .map_err(db)?
        .is_some_and(|v| v.value() == LANDED_REVISION);
    Ok((!current)
        .then_some("the index's landed rows follow an earlier rule; it is rebuilt from the log"))
}

/// The name of canon's ref.
const CANON_REF: &str = "canon";

/// Canon's head and the landed rows as (change, landing) ([`Index::canon_and_landed`]).
pub(crate) type CanonRows = (Option<Hash>, Vec<(Hash, Hash)>);

/// Whether ref `name` set to `value` is a complete history ref (`meta/sync/<remote>/history`,
/// D-GGTYA): the write that completes a history.
fn completes_history(name: &str, value: &[u8]) -> bool {
    if !name.starts_with(crate::sync_state::SYNC_REF) {
        return false;
    }
    matches!(
        crate::sync_state::check_ref(name, value),
        Ok(Some(crate::sync_state::SyncValue::History(h))) if h.complete
    )
}

/// The landing a `canon` ref value names: None for an empty value, and for a value that is no
/// hash (fsck reports that ref; no landing reads landed on it).
fn canon_value(v: &[u8]) -> Option<Hash> {
    <[u8; 32]>::try_from(v).ok().map(Hash)
}

/// A [`LANDING_CARRIES`] value: a byte 0, or 1 and `prev`, then each change's hash.
fn carries_value(prev: Option<&Hash>, changes: &[Hash]) -> Vec<u8> {
    let mut v = Vec::with_capacity(33 + 32 * changes.len());
    match prev {
        None => v.push(0),
        Some(p) => {
            v.push(1);
            v.extend_from_slice(&p.0);
        }
    }
    for c in changes {
        v.extend_from_slice(&c.0);
    }
    v
}

/// A [`LANDING_CARRIES`] value read back: `prev` and the changes.
fn carries_from(v: &[u8]) -> Result<(Option<Hash>, Vec<Hash>), StoreError> {
    let bad = || StoreError::Decode(format!("landing carries entry of {} bytes", v.len()));
    let (prev, rest) = match v.split_first() {
        Some((0, rest)) => (None, rest),
        Some((1, rest)) if rest.len() >= 32 => (
            Some(hash_from(&rest[..32], "landing carries entry")?),
            &rest[32..],
        ),
        _ => return Err(bad()),
    };
    let (changes, tail) = rest.as_chunks::<32>();
    if !tail.is_empty() {
        return Err(bad());
    }
    Ok((prev, changes.iter().map(|c| Hash(*c)).collect()))
}

/// Moves the [`LANDED`] rows from canon's head `was` to `now` (D-QCE8M, D-NME32), in the commit
/// that moves the ref. The landings from `now` back to `was` extend canon: each change they
/// carry, and each change its `replayed_from` chain reaches, gets a row when it has none, the
/// oldest landing first, so a row keeps the oldest carrier. The chain reaches as far as the
/// links the index holds: a later link is [`land_sources`]'s. A move that does not extend canon
/// (`was` is not on `now`'s chain) empties the table and walks `now`'s whole chain, so a chain
/// that left canon lands nothing. The walk ends at a landing the index does not hold. Staged
/// ([`Index::stage`]), the emptied table is a delta whose `landed` is cleared, with the rows of
/// the walk.
fn follow_canon(
    rows: &mut impl TableRows,
    was: Option<Hash>,
    now: Option<Hash>,
) -> Result<(), StoreError> {
    if was == now {
        return Ok(());
    }
    // no chain is longer than the landings the index holds: a longer walk is a loop of
    // damaged rows, and ends
    let most = rows.len(Tbl::LandingCarries)?;
    let mut chain: Vec<(Hash, Vec<Hash>)> = Vec::new();
    let mut extends = was.is_none();
    let mut at = now;
    while let Some(l) = at {
        if Some(l) == was {
            extends = true;
            break;
        }
        if chain.len() as u64 >= most {
            break;
        }
        let Some(row) = rows.get(Tbl::LandingCarries, &l.0[..])? else {
            break;
        };
        let (prev, changes) = carries_from(&row)?;
        chain.push((l, changes));
        at = prev;
    }
    if !extends {
        rows.clear(Tbl::Landed)?;
    }
    for (l, changes) in chain.iter().rev() {
        for c in changes {
            for x in replay_chain(rows, *c)? {
                if rows.get(Tbl::Landed, &x.0[..])?.is_none() {
                    rows.set(Tbl::Landed, &x.0[..], &l.0[..])?;
                }
            }
        }
    }
    Ok(())
}

/// `change`, then each change its `replayed_from` chain reaches in [`REPLAYS`].
fn replay_chain(rows: &mut impl TableRows, change: Hash) -> Result<Vec<Hash>, StoreError> {
    let mut out = vec![change];
    // a repeated hash is a loop of damaged rows, and ends the walk; no row is counted, since
    // a staged apply's count reads each row its delta holds
    let mut seen = HashSet::from([change]);
    let mut at = change;
    while let Some(v) = rows.get(Tbl::Replays, &at.0[..])? {
        at = hash_from(&v, "replay entry")?;
        if !seen.insert(at) {
            break;
        }
        out.push(at);
    }
    Ok(out)
}

/// Gives `landing`, the landed row of a change that replays `source`, to `source` and to each
/// change its chain reaches: a change with no row gets it, and a row with a newer landing of
/// canon is replaced by it. Any other row is kept.
fn land_sources(rows: &mut impl TableRows, source: Hash, landing: Hash) -> Result<(), StoreError> {
    for x in replay_chain(rows, source)? {
        let replace = match rows.get(Tbl::Landed, &x.0[..])? {
            None => true,
            Some(row) => row[..] != landing.0[..] && newer_on_canon(rows, &row, &landing)?,
        };
        if replace {
            rows.set(Tbl::Landed, &x.0[..], &landing.0[..])?;
        }
    }
    Ok(())
}

/// Whether the landing `row` names is newer than `than`: a walk from canon's head meets it
/// first. False when the walk meets `than` first, or neither.
fn newer_on_canon(rows: &mut impl TableRows, row: &[u8], than: &Hash) -> Result<bool, StoreError> {
    let mut at = rows
        .get(Tbl::Refs, CANON_REF.as_bytes())?
        .and_then(|v| canon_value(&v));
    // a repeated landing is a loop of damaged rows, and ends the walk
    let mut seen = HashSet::new();
    while let Some(l) = at {
        if l == *than || !seen.insert(l) {
            break;
        }
        if l.0[..] == *row {
            return Ok(true);
        }
        let Some(carries) = rows.get(Tbl::LandingCarries, &l.0[..])? else {
            break;
        };
        at = carries_from(&carries)?.0;
    }
    Ok(false)
}

/// What an apply computation found beyond its rows: whether a redaction mask row was set, so
/// the index's readers must read the mask (`Index::redacted`).
#[derive(Default)]
pub(crate) struct Effects {
    pub(crate) masks: bool,
}

/// The one computation of every row change that applying `entries` makes (D-ZNZZK "One
/// computation, two uses"), over `rows`: [`Index::apply`] runs it over the write transaction,
/// which writes each change, and [`Index::stage`] over a read transaction under a delta. With
/// `upto`, the write's positions (`indexed_upto`, and the counts and landed rows kept to it)
/// are set too.
pub(crate) fn derive_rows(
    rows: &mut impl TableRows,
    entries: &[IndexEntry],
    upto: Option<Location>,
    effects: &mut Effects,
) -> Result<(), StoreError> {
    // a redaction apply marks the index: its file may hold what the removal erases
    let mut applied_removal = false;
    // the capacity counts: the keys whose frame just indexed was their first,
    // until that frame's links are charged, and what this commit adds. A later frame of
    // the same key removes its mark, so only the first frame's links are charged however
    // the frames split across commits
    let mut first: std::collections::HashSet<[u8; 33]> = std::collections::HashSet::new();
    let (mut add_objects, mut add_edges) = (0u64, 0u64);
    // what a holder under `snapshot_delta` takes back off (see [`HOLDER_COUNTS`])
    let (mut add_snapshots, mut add_snapshot_edges, mut add_states) = (0u64, 0u64, 0u64);
    for e in entries {
        match e {
            IndexEntry::Object { kind, hash, loc } => {
                let at = enc(loc);
                let key = typed_key(*kind, hash);
                let new = !rows.set(Tbl::Typed, &key[..], &at[..])?;
                if new && crate::object_refs::is_portable(*kind) {
                    add_objects += 1;
                    add_snapshots += u64::from(*kind == kinds::SNAPSHOT);
                    first.insert(key);
                } else {
                    first.remove(&key);
                }
                // the untyped entry keeps the first frame written with this hash
                if rows.get(Tbl::Objects, &hash.0[..])?.is_none() {
                    rows.set(Tbl::Objects, &hash.0[..], &at[..])?;
                }
            }
            IndexEntry::Links { kind, hash, links } => {
                if first.remove(&typed_key(*kind, hash)) {
                    add_edges += links;
                    match *kind {
                        kinds::SNAPSHOT => add_snapshot_edges += links,
                        kinds::LANDING => add_states += 1,
                        _ => {}
                    }
                }
            }
            IndexEntry::LandingDepth { landing, prev } => {
                fold_depth(rows, landing, prev.as_ref())?;
            }
            IndexEntry::Producer { version, change } => {
                let mut key = [0u8; 64];
                key[..32].copy_from_slice(&version.0);
                key[32..].copy_from_slice(&change.0);
                rows.set(Tbl::Producers, &key[..], &[][..])?;
            }
            IndexEntry::Ref(name, value) => {
                // canon's head before the move, read in this commit
                let was = match name.as_str() {
                    CANON_REF => Some(
                        rows.get(Tbl::Refs, CANON_REF.as_bytes())?
                            .and_then(|v| canon_value(&v)),
                    ),
                    _ => None,
                };
                rows.set(Tbl::Refs, name.as_bytes(), &value[..])?;
                if name.starts_with(OPEN_PREFIX) {
                    if value.is_empty() {
                        rows.remove(Tbl::OpenProposals, name.as_bytes())?;
                    } else {
                        rows.set(Tbl::OpenProposals, name.as_bytes(), &value[..])?;
                    }
                }
                // a history completion (D-GGTYA): canon's rows were kept to the
                // frontier while the history was arriving; its records are held now,
                // so the rows are rebuilt over canon's whole chain
                let completes = completes_history(name, value);
                let moves = match was {
                    Some(was) => Some((was, canon_value(value))),
                    None if completes => {
                        rows.clear(Tbl::Landed)?;
                        let head = rows
                            .get(Tbl::Refs, CANON_REF.as_bytes())?
                            .and_then(|v| canon_value(&v));
                        Some((None, head))
                    }
                    None => None,
                };
                if let Some((was, now)) = moves {
                    follow_canon(rows, was, now)?;
                }
            }
            IndexEntry::ViewOp { view, op } => {
                let mut key = name_prefix(view);
                key.extend_from_slice(&op.0);
                rows.set(Tbl::ViewOps, &key[..], &[][..])?;
            }
            IndexEntry::Landed { change, landing } => {
                // the first landing that carried a change keeps it
                if rows.get(Tbl::Landed, &change.0[..])?.is_none() {
                    rows.set(Tbl::Landed, &change.0[..], &landing.0[..])?;
                }
            }
            IndexEntry::LandingCarries {
                landing,
                prev,
                changes,
            } => {
                // a later frame of the same landing names the same fields
                if rows.get(Tbl::LandingCarries, &landing.0[..])?.is_none() {
                    rows.set(
                        Tbl::LandingCarries,
                        &landing.0[..],
                        &carries_value(prev.as_ref(), changes)[..],
                    )?;
                    for c in changes {
                        let mut key = Vec::with_capacity(64);
                        key.extend_from_slice(&c.0);
                        key.extend_from_slice(&landing.0);
                        rows.set(Tbl::Carriers, &key[..], &[][..])?;
                    }
                }
            }
            IndexEntry::Replay { change, source } => {
                if rows.get(Tbl::Replays, &change.0[..])?.is_none() {
                    rows.set(Tbl::Replays, &change.0[..], &source.0[..])?;
                    // a change landed before its record arrived (a clone's state takes the
                    // landing first): its sources are landed by the same landing
                    if let Some(row) = rows.get(Tbl::Landed, &change.0[..])? {
                        let landing = hash_from(&row, "landed entry")?;
                        land_sources(rows, *source, landing)?;
                    }
                }
            }
            IndexEntry::Deleted { block, change } => {
                let mut key = name_prefix(block.as_str());
                key.extend_from_slice(&change.0);
                rows.set(Tbl::Deleters, &key[..], &[][..])?;
            }
            IndexEntry::TensionOpen { id, record } => {
                rows.set(Tbl::OpenTensions, &id.0[..], &record.0[..])?;
            }
            IndexEntry::TensionShut { id } => {
                rows.remove(Tbl::OpenTensions, &id.0[..])?;
            }
            IndexEntry::SuspectOpen { key, record } => {
                rows.set(Tbl::OpenSuspects, &key.0[..], &record.0[..])?;
            }
            IndexEntry::SuspectShut { key } => {
                rows.remove(Tbl::OpenSuspects, &key.0[..])?;
            }
            IndexEntry::RedactionRequest {
                request,
                carrier,
                objects,
                spans,
            } => {
                redaction_request(rows, request, carrier, objects, spans)?;
            }
            IndexEntry::RedactionApply {
                apply,
                request,
                loc,
            } => {
                applied_removal = true;
                redaction_apply(rows, effects, apply, request, loc)?;
            }
            IndexEntry::RedactionCarried {
                carried,
                request,
                loc,
                spans,
            } => {
                redaction_carried(rows, effects, carried, request, loc, spans)?;
            }
            IndexEntry::Signature { subject, signature } => {
                rows.set(
                    Tbl::Signatures,
                    &signature_key(subject, signature)[..],
                    &[][..],
                )?;
            }
            IndexEntry::SnapshotDelta { landing, delta, at } => {
                let kept = match rows.get(Tbl::SnapshotDeltas, &landing.0[..])? {
                    Some(v) => Some(hash_at_from(&v, "snapshot delta entry")?.0),
                    None => None,
                };
                match kept {
                    // a repeated physical copy of the same delta is no second delta
                    Some(k) if k == *delta => {}
                    Some(_) => {
                        return Err(StoreError::Decode(format!(
                            "landing {landing}: expected exactly one snapshot delta"
                        )));
                    }
                    None => {
                        rows.set(
                            Tbl::SnapshotDeltas,
                            &landing.0[..],
                            &hash_at_value(delta, at)[..],
                        )?;
                    }
                }
            }
            IndexEntry::PlanSeal { landing, seal, at } => {
                if rows.get(Tbl::PlanSeals, &landing.0[..])?.is_none() {
                    rows.set(Tbl::PlanSeals, &landing.0[..], &hash_at_value(seal, at)[..])?;
                }
            }
            IndexEntry::PlanDecision {
                decision,
                landing_at,
                seal,
                at,
            } => {
                let mut key = name_prefix(decision.as_str());
                key.extend_from_slice(&loc_key(landing_at));
                if rows.get(Tbl::PlanDecisions, &key[..])?.is_none() {
                    rows.set(Tbl::PlanDecisions, &key[..], &hash_at_value(seal, at)[..])?;
                }
            }
            IndexEntry::PlanProposal { proposal, plan, at } => {
                if rows.get(Tbl::PlanProposals, &proposal.0[..])?.is_none() {
                    rows.set(
                        Tbl::PlanProposals,
                        &proposal.0[..],
                        &hash_at_value(plan, at)[..],
                    )?;
                }
            }
            IndexEntry::AssessmentProposal {
                proposal,
                assessment,
                at,
            } => {
                rows.set(
                    Tbl::AssessmentProposals,
                    &version_at_key(proposal, at)[..],
                    &assessment.0[..],
                )?;
            }
            IndexEntry::DisputeLanding {
                landing,
                dispute,
                at,
            } => {
                rows.set(
                    Tbl::DisputeLandings,
                    &hash_at_value(landing, at)[..],
                    &dispute.0[..],
                )?;
            }
            IndexEntry::DisputeResolved {
                dispute,
                resolution,
                at,
            } => {
                rows.set(
                    Tbl::DisputeResolutions,
                    &hash_at_value(dispute, at)[..],
                    &resolution.0[..],
                )?;
            }
            IndexEntry::BriefedChange { at } => {
                // the log is indexed in order, so the first one kept is the lowest
                if rows
                    .get(Tbl::Meta, FIRST_BRIEFED_CHANGE_KEY.as_bytes())?
                    .is_none()
                {
                    rows.set(Tbl::Meta, FIRST_BRIEFED_CHANGE_KEY.as_bytes(), &enc(at)[..])?;
                }
            }
            IndexEntry::DeferralAccept { block, cause, .. }
            | IndexEntry::DeferralClear { block, cause, .. } => {
                let key = pair_key(block, cause);
                let row = match rows.get(Tbl::PlanDeferrals, &key[..])? {
                    Some(v) => Some(deferral_from(&v)?),
                    None => None,
                };
                if let Some(next) = crate::plan::reduce(row, e)
                    && Some(next) != row
                {
                    rows.set(
                        Tbl::PlanDeferrals,
                        &key[..],
                        &postcard::to_allocvec(&next).map_err(|e| {
                            StoreError::Db(format!("a deferral row does not encode: {e}"))
                        })?[..],
                    )?;
                }
            }
        }
    }
    if applied_removal {
        rows.set(Tbl::Meta, ERASE_DUE_KEY.as_bytes(), &[1u8][..])?;
    }
    if add_objects > 0 || add_edges > 0 {
        for (key, add) in [
            (OBJECTS_COUNT_KEY, add_objects),
            (EDGES_COUNT_KEY, add_edges),
            (SNAPSHOT_OBJECTS_KEY, add_snapshots),
            (SNAPSHOT_EDGES_KEY, add_snapshot_edges),
            (STATE_EDGES_KEY, add_states),
        ] {
            // the feature's counts are written once they are not zero
            if add == 0 && key != OBJECTS_COUNT_KEY && key != EDGES_COUNT_KEY {
                continue;
            }
            let was = rows
                .get(Tbl::HolderCounts, key)?
                .map(|v| u64_from(&v))
                .transpose()?
                .unwrap_or(0);
            rows.set(
                Tbl::HolderCounts,
                key,
                &was.saturating_add(add).to_le_bytes()[..],
            )?;
        }
    }
    if let Some(upto) = upto {
        rows.set(Tbl::Meta, b"indexed_upto", &enc(&upto)[..])?;
        // the counts above are kept to `upto` in this same commit
        rows.set(Tbl::Meta, COUNTS_UPTO_KEY.as_bytes(), &enc(&upto)[..])?;
        // and so are the landed rows, by this rdy's rule
        rows.set(Tbl::Meta, LANDED_UPTO_KEY.as_bytes(), &enc(&upto)[..])?;
    }
    Ok(())
}

impl Index {
    pub fn open(path: &Path) -> Result<Index, StoreError> {
        Index::with_tables(
            capped_builder()
                .create(path)
                .map_err(|e| open_error(path, e))?,
        )
    }

    /// Opens the index and verifies every page checksum (about 30 ms per 300k objects). Whether
    /// the file was clean is reported, not enforced: the caller decides whether a file redb had to
    /// repair is damage (set aside and rebuilt) or a rollback after a kill (trusted, then caught
    /// up). An error from redb is still an error.
    pub fn open_checked(path: &Path) -> Result<CheckedIndex, StoreError> {
        match Index::open_checked_or_outdated(path)? {
            Checked::Index(c) => Ok(c),
            Checked::Outdated(why, _) => Err(StoreError::Db(why.into())),
        }
    }

    /// [`Index::open_checked`], but an index an earlier rdy wrote, which lacks a table this rdy
    /// reads ([`missing_table`]), is `Checked::Outdated` instead of an error, with the file
    /// closed: it is not damaged, and the open replaces it.
    pub(crate) fn open_checked_or_outdated(path: &Path) -> Result<Checked, StoreError> {
        let repaired = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&repaired);
        let mut database = capped_builder()
            .set_repair_callback(move |_| seen.store(true, Ordering::Relaxed))
            .create(path)
            .map_err(|e| open_error(path, e))?;
        let clean = database.check_integrity().map_err(db)?;
        if clean {
            let r = database.begin_read().map_err(db)?;
            let names: Vec<String> = r
                .list_tables()
                .map_err(db)?
                .map(|t| t.name().to_string())
                .collect();
            let landed_rule = landed_rule_outdated(&r, &names)?;
            if let Some(why) = missing_table(&names).or(landed_rule) {
                // the boundary the replacement would otherwise lose, read in this transaction
                let acked = if names.iter().any(|n| n == META.name()) {
                    let meta = r.open_table(META).map_err(db)?;
                    let at = meta.get("indexed_upto").map_err(db)?;
                    at.map(|v| dec(v.value())).transpose()?
                } else {
                    None
                };
                return Ok(Checked::Outdated(why, acked));
            }
            drop(r);
        }
        Ok(Checked::Index(CheckedIndex {
            index: Index::with_tables(database)?,
            clean,
            repaired_at_open: repaired.load(Ordering::Relaxed),
        }))
    }

    fn with_tables(database: Database) -> Result<Index, StoreError> {
        let w = database.begin_write().map_err(db)?;
        let names: Vec<String> = w
            .list_tables()
            .map_err(db)?
            .map(|t| t.name().to_string())
            .collect();
        if let Some(why) = missing_table(&names) {
            return Err(StoreError::Db(why.into()));
        }
        let has = |name: &str| names.iter().any(|n| n == name);
        // an index written before the open-proposal table existed gets it filled from its refs,
        // once, in this commit
        let had_open = has(OPEN_PROPOSALS.name());
        {
            w.open_table(OBJECTS).map_err(db)?;
            w.open_table(TYPED).map_err(db)?;
            w.open_table(PRODUCERS).map_err(db)?;
            w.open_table(VIEW_OPS).map_err(db)?;
            w.open_table(LANDED).map_err(db)?;
            w.open_table(LANDING_CARRIES).map_err(db)?;
            w.open_table(REPLAYS).map_err(db)?;
            w.open_table(CARRIERS).map_err(db)?;
            w.open_table(DELETERS).map_err(db)?;
            w.open_table(REFS).map_err(db)?;
            w.open_table(OPEN_TENSIONS).map_err(db)?;
            w.open_table(OPEN_SUSPECTS).map_err(db)?;
            w.open_table(META).map_err(db)?;
            w.open_table(REDACTION_CARRIERS).map_err(db)?;
            w.open_table(REDACTION_ITEMS).map_err(db)?;
            w.open_table(REDACTION_OBJECTS).map_err(db)?;
            w.open_table(REDACTION_APPLIED).map_err(db)?;
            w.open_table(REDACTION_ACTIVE).map_err(db)?;
            w.open_table(REDACTION_SPANS).map_err(db)?;
            w.open_table(REDACTION_CARRIED_AT).map_err(db)?;
            w.open_table(SIGNATURES).map_err(db)?;
            w.open_table(PLAN_SEALS).map_err(db)?;
            w.open_table(PLAN_DECISIONS).map_err(db)?;
            w.open_table(PLAN_DEFERRALS).map_err(db)?;
            w.open_table(PLAN_PROPOSALS).map_err(db)?;
            w.open_table(ASSESSMENT_PROPOSALS).map_err(db)?;
            w.open_table(DISPUTE_LANDINGS).map_err(db)?;
            w.open_table(DISPUTE_RESOLUTIONS).map_err(db)?;
            w.open_table(HOLDER_COUNTS).map_err(db)?;
            w.open_table(LANDING_DEPTHS).map_err(db)?;
            w.open_table(LANDING_WAITS).map_err(db)?;
            w.open_table(SNAPSHOT_DELTAS).map_err(db)?;
            // an index that has applied no write holds no landed row: its rows follow this
            // rdy's rule from the start. One that has keeps the revision it has
            {
                let mut meta = w.open_table(META).map_err(db)?;
                if meta.get("indexed_upto").map_err(db)?.is_none() {
                    meta.insert(LANDED_REVISION_KEY, LANDED_REVISION)
                        .map_err(db)?;
                }
            }
            // an index written before the diagram cache gains its table empty: no refusal and
            // no rebuild, since a drawing is never read as absent data
            w.open_table(DIAGRAMS).map_err(db)?;
            let mut open = w.open_table(OPEN_PROPOSALS).map_err(db)?;
            if !had_open {
                let refs = w.open_table(REFS).map_err(db)?;
                for item in refs.range(OPEN_PREFIX..).map_err(db)? {
                    let (k, v) = item.map_err(db)?;
                    if !k.value().starts_with(OPEN_PREFIX) {
                        break;
                    }
                    if !v.value().is_empty() {
                        open.insert(k.value(), v.value()).map_err(db)?;
                    }
                }
            }
        }
        commit_txn(w, true)?;
        let redacted = {
            let r = database.begin_read().map_err(db)?;
            let t = r.open_table(REDACTION_ACTIVE).map_err(db)?;
            t.first().map_err(db)?.is_some()
        };
        Ok(Index {
            core: Arc::new(IndexCore {
                db: database,
                metrics: Mutex::new(()),
                #[cfg(test)]
                probe: Mutex::new(None),
                redacted: AtomicBool::new(redacted),
                reads: AtomicU64::new(0),
                eraser: Eraser::default(),
            }),
            overlay: None,
        })
    }

    /// Applies `entries` and moves `indexed_upto` to `upto` in one commit that is not durable: a
    /// kill or power loss can lose it, so it must be reproducible from the log. The next durable
    /// commit (`checkpoint`, `apply_durable`) makes it and every earlier one durable.
    pub fn apply(&self, entries: &[IndexEntry], upto: Location) -> Result<(), StoreError> {
        self.apply_with(entries, upto, Durability::None)
    }

    /// `apply`, durable when it returns. No store path calls it: it is the test hook that builds a
    /// durable index lagging the log.
    pub fn apply_durable(&self, entries: &[IndexEntry], upto: Location) -> Result<(), StoreError> {
        self.apply_with(entries, upto, Durability::Immediate)
    }

    /// A durable commit that records the current `indexed_upto` as `checkpointed_upto`, which
    /// makes every earlier non-durable commit durable. It always writes, so redb never skips it
    /// as an empty commit.
    pub fn checkpoint(&self) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        {
            let mut meta = w.open_table(META).map_err(db)?;
            let upto = match meta.get("indexed_upto").map_err(db)? {
                Some(v) => v.value().to_vec(),
                None => enc(&Location {
                    segment: 0,
                    offset: 0,
                }),
            };
            meta.insert("checkpointed_upto", &upto[..]).map_err(db)?;
        }
        commit(w, true)?;
        Ok(())
    }

    /// The write of [`Index::apply`]: the one row computation (`derive_rows`) over the write
    /// transaction, which writes each change, then one commit.
    fn apply_with(
        &self,
        entries: &[IndexEntry],
        upto: Location,
        durability: Durability,
    ) -> Result<(), StoreError> {
        let mut w = self.begin_write()?;
        w.set_durability(durability).map_err(db)?;
        {
            let mut rows = WriteRows::new(&w);
            let mut effects = Effects::default();
            let derived = derive_rows(&mut rows, entries, Some(upto), &mut effects);
            // a mask row may be in this commit: its readers read the mask from now on
            if effects.masks {
                self.core.redacted.store(true, Ordering::Release);
            }
            derived?;
        }
        commit(w, !matches!(durability, Durability::None))?;
        Ok(())
    }

    pub fn object(&self, h: &Hash) -> Result<Option<Location>, StoreError> {
        let r = self.view()?;
        let t = r.table(OBJECTS).map_err(db)?;
        match t.get(&h.0[..]).map_err(db)? {
            Some(v) => Ok(Some(dec(v.value())?)),
            None => Ok(None),
        }
    }

    /// The location of the object of `kind` with hash `h`.
    pub fn typed(&self, kind: u8, h: &Hash) -> Result<Option<Location>, StoreError> {
        typed_in(&self.view()?, kind, h)
    }

    /// The changes with an op that produces `version`, in ascending hash order.
    pub fn producers(&self, version: &Hash) -> Result<Vec<Hash>, StoreError> {
        producers_in(&self.view()?, version)
    }

    /// Calls `f` with the hash of every stored object of `kind`, once each, in ascending hash
    /// order: one read of the typed table, no log walk. An object whose payload a redaction
    /// removed is still stored (its frame and hash remain).
    pub fn for_each_object_of(
        &self,
        kind: u8,
        f: impl FnMut(Hash) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        for_each_object_of_in(&self.view()?, kind, f)
    }

    /// A read transaction of the index, counted ([`Index::read_transactions`]): the live
    /// index, which [`Index::stage`] stages a move over.
    fn begin_read(&self) -> Result<redb::ReadTransaction, StoreError> {
        self.core.reads.fetch_add(1, Ordering::Relaxed);
        self.core.db.begin_read().map_err(db)
    }

    /// A read of the index for a query: the read transaction this thread holds over the index
    /// ([`Index::hold_read`]), else a counted one of its own, under this index's overlay, if it
    /// has one. Every query opens its tables through it ([`ReadTables::table`]). An overlay
    /// reads only over the index it was prepared on: once the live index moved past it, every
    /// read under it refuses, and no row of it reaches a read of another state.
    fn view(&self) -> Result<IndexView, StoreError> {
        let txn = match self.held_read() {
            Some(held) => ViewTxn::Held(held),
            None => ViewTxn::Own(self.begin_read()?),
        };
        if let Some(o) = &self.overlay {
            let live = acknowledged_in(&*txn)?.unwrap_or(Location {
                segment: 0,
                offset: 0,
            });
            if live != o.base() {
                return Err(stale_overlay(o.base(), live));
            }
        }
        Ok(IndexView::new(txn, self.overlay.clone()))
    }

    /// This index with `overlay` over it: every query of the handle reads the live index under
    /// the overlay. The handle shares this one's database and writes nothing.
    pub(crate) fn with_overlay(&self, overlay: Arc<IndexOverlay>) -> Index {
        Index {
            core: Arc::clone(&self.core),
            overlay: Some(overlay),
        }
    }

    /// Whether this handle reads under a move overlay.
    pub(crate) fn has_overlay(&self) -> bool {
        self.overlay.is_some()
    }

    /// The read transactions this index has begun (a test hook: a closure walk begins one).
    #[doc(hidden)]
    pub fn read_transactions(&self) -> u64 {
        self.core.reads.load(Ordering::Relaxed)
    }

    /// The bytes the database's page cache holds now, its read cache and its write buffer
    /// together, as redb's own counters (`cache_metrics`) measure them. redb evicts read-cache
    /// pages to keep it within [`INDEX_CACHE_BYTES`]. It counts a page twice while both hold it
    /// (after a commit with no durability), so the figure may exceed the bytes the cache's pages
    /// take, never fall short of them.
    pub fn cache_bytes(&self) -> usize {
        self.sample_cache(|db| db.cache_stats().used_bytes())
    }

    /// Runs `sample` on the database with the cache-metrics gate held, so no write transaction
    /// is part way ([`IndexCore::metrics`]). The one door to the cache's statistics.
    fn sample_cache<T>(&self, sample: impl FnOnce(&Database) -> T) -> T {
        let _gate = self.core.metrics_gate();
        sample(&self.core.db)
    }

    /// Begins a write transaction with the cache-metrics gate held, taken before the
    /// transaction begins ([`IndexWrite`]). Every write of a shared index begins here.
    fn begin_write(&self) -> Result<IndexWrite<'_>, StoreError> {
        let gate = self.core.metrics_gate();
        let txn = self.core.db.begin_write().map_err(db)?;
        Ok(IndexWrite {
            txn,
            _gate: gate,
            #[cfg(test)]
            probe: self
                .core
                .probe
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        })
    }

    /// Test hook: from now on, `probe` hears this index's gate events (`None` removes it).
    #[cfg(test)]
    pub(crate) fn set_gate_probe_for_tests(&self, probe: Option<Probe>) {
        *self.core.probe.lock().unwrap_or_else(|e| e.into_inner()) = probe;
    }

    /// Writes `rows` rows of `size` bytes each to a table of their own, `per` rows to a durable
    /// commit: pages the database's cache takes as they are written (a test hook that fills the
    /// cache past its cap; no store path reads the table).
    #[cfg(test)]
    pub(crate) fn fill_cache_for_tests(&self, rows: usize, size: usize, per: usize) {
        const FILL: TableDefinition<u64, &[u8]> = TableDefinition::new("test_cache_fill");
        let value = vec![0x5a_u8; size];
        for start in (0..rows).step_by(per.max(1)) {
            let w = self.begin_write().unwrap();
            {
                let mut t = w.open_table(FILL).unwrap();
                for i in start..(start + per).min(rows) {
                    t.insert(i as u64, &value[..]).unwrap();
                }
            }
            commit(w, true).unwrap();
        }
    }

    /// One read transaction for a closure walk ([`IndexRead`]): every query of the walk reads
    /// the index as it stood when this began.
    pub(crate) fn read_for_closure(&self) -> Result<IndexRead, StoreError> {
        let txn = self.view()?;
        // an apply sets the flag before its commit, so a row this transaction sees is flagged
        let redacted = self.any_redaction_active();
        Ok(IndexRead { txn, redacted })
    }
}

/// [`Index::producers`] in the read transaction `r`.
fn producers_in(r: &impl ReadTables, version: &Hash) -> Result<Vec<Hash>, StoreError> {
    let t = r.table(PRODUCERS).map_err(db)?;
    let mut out = vec![];
    for item in t.range(&version.0[..]..).map_err(db)? {
        let (k, _) = item.map_err(db)?;
        let key = k.value();
        if !key.starts_with(&version.0) {
            break;
        }
        // every key is a version and a change, 64 bytes; anything else is damage
        out.push(hash_from(&key[32..], "producer entry")?);
    }
    Ok(out)
}

/// [`Index::landing_of`] in the read transaction `r`.
fn landing_of_in(r: &impl ReadTables, change: &Hash) -> Result<Option<Hash>, StoreError> {
    let t = r.table(LANDED).map_err(db)?;
    match t.get(&change.0[..]).map_err(db)? {
        Some(v) => Ok(Some(hash_from(v.value(), "landed entry")?)),
        None => Ok(None),
    }
}

/// The location of the object of `kind` with hash `h`, read in `r`.
fn typed_in(r: &impl ReadTables, kind: u8, h: &Hash) -> Result<Option<Location>, StoreError> {
    let t = r.table(TYPED).map_err(db)?;
    match t.get(&typed_key(kind, h)[..]).map_err(db)? {
        Some(v) => Ok(Some(dec(v.value())?)),
        None => Ok(None),
    }
}

/// [`Index::for_each_object_of`] in the read transaction `r`.
fn for_each_object_of_in(
    r: &impl ReadTables,
    kind: u8,
    mut f: impl FnMut(Hash) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    {
        let t = r.table(TYPED).map_err(db)?;
        for item in t.iter().map_err(db)? {
            let (k, _) = item.map_err(db)?;
            let key = k.value();
            // every key is a hash and a kind byte, 33 bytes; anything else is damage
            if key.len() != 33 {
                return Err(StoreError::Decode(format!(
                    "typed entry is {} bytes, expected 33",
                    key.len()
                )));
            }
            if key[32] == kind {
                f(hash_from(&key[..32], "typed entry")?)?;
            }
        }
    }
    Ok(())
}

impl Index {
    /// [`Index::for_each_object_of`] for the objects of `kind` whose hash's lower-case hex
    /// starts with `hex`: a range read of the typed table from the prefix's whole bytes, not a
    /// walk of the whole table. A `hex` that is not lower-case hex names no object.
    pub fn for_each_object_of_with_prefix(
        &self,
        kind: u8,
        hex: &str,
        mut f: impl FnMut(Hash) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        if hex.len() > 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Ok(());
        }
        let nibble = |b: u8| if b <= b'9' { b - b'0' } else { b - b'a' + 10 };
        let whole: Vec<u8> = hex
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[hi, lo]| (nibble(hi) << 4) | nibble(lo))
            .collect();
        let r = self.view()?;
        let t = r.table(TYPED).map_err(db)?;
        for item in t.range(&whole[..]..).map_err(db)? {
            let (k, _) = item.map_err(db)?;
            let key = k.value();
            if !key.starts_with(&whole) {
                break;
            }
            // every key is a hash and a kind byte, 33 bytes; anything else is damage
            if key.len() != 33 {
                return Err(StoreError::Decode(format!(
                    "typed entry is {} bytes, expected 33",
                    key.len()
                )));
            }
            if key[32] != kind {
                continue;
            }
            let h = hash_from(&key[..32], "typed entry")?;
            // an odd prefix's last digit is the high nibble of the next byte
            if hex.len() % 2 == 1 && !h.to_string().starts_with(hex) {
                continue;
            }
            f(h)?;
        }
        Ok(())
    }

    /// The ops of `view`'s chain, in ascending hash order.
    pub fn view_ops(&self, view: &str) -> Result<Vec<Hash>, StoreError> {
        let r = self.view()?;
        let t = r.table(VIEW_OPS).map_err(db)?;
        hashes_under(&t, view, "view op entry")
    }

    /// The changes with an op that deletes `block`, in ascending hash order.
    pub fn deleters(&self, block: &BlockId) -> Result<Vec<Hash>, StoreError> {
        let r = self.view()?;
        let t = r.table(DELETERS).map_err(db)?;
        hashes_under(&t, block.as_str(), "deleter entry")
    }

    /// For each of `blocks` that has a deleter, its deleters in ascending hash order, each with
    /// the landing that carried it into canon and that landing's location, if one has: one read
    /// transaction for all of them, and none when `blocks` is empty.
    #[allow(clippy::type_complexity)]
    pub fn deleter_rows<'a>(
        &self,
        blocks: impl IntoIterator<Item = &'a BlockId>,
    ) -> Result<BTreeMap<BlockId, Vec<(Hash, Option<(Hash, Location)>)>>, StoreError> {
        let mut blocks = blocks.into_iter().peekable();
        if blocks.peek().is_none() {
            return Ok(BTreeMap::new());
        }
        let r = self.view()?;
        let deleters = r.table(DELETERS).map_err(db)?;
        let mut out = BTreeMap::new();
        let mut tables = None;
        for block in blocks {
            if out.contains_key(block) {
                continue;
            }
            let changes = hashes_under(&deleters, block.as_str(), "deleter entry")?;
            if changes.is_empty() {
                continue;
            }
            if tables.is_none() {
                tables = Some((r.table(LANDED).map_err(db)?, r.table(TYPED).map_err(db)?));
            }
            let (landed, typed) = tables.as_ref().expect("opened above");
            let mut rows = Vec::with_capacity(changes.len());
            for c in changes {
                let at = match landed.get(&c.0[..]).map_err(db)? {
                    Some(v) => {
                        let l = hash_from(v.value(), "landed entry")?;
                        let loc = typed
                            .get(&typed_key(crate::kinds::LANDING, &l)[..])
                            .map_err(db)?
                            .ok_or(StoreError::NotFound(l))?;
                        Some((l, dec(loc.value())?))
                    }
                    None => None,
                };
                rows.push((c, at));
            }
            out.insert(block.clone(), rows);
        }
        Ok(out)
    }

    /// The oldest landing of current canon's chain that carries `change`, or that carries a
    /// change whose `replayed_from` chain reaches it (D-NME32); None for any other change. A
    /// reader that needs the first carrier in log order reads the log.
    pub fn landing_of(&self, change: &Hash) -> Result<Option<Hash>, StoreError> {
        landing_of_in(&self.view()?, change)
    }

    /// Whether the LANDING frame of `landing` carries `change` itself: one key read. It follows
    /// no replay.
    pub fn carries(&self, landing: &Hash, change: &Hash) -> Result<bool, StoreError> {
        let r = self.view()?;
        let t = r.table(CARRIERS).map_err(db)?;
        let mut key = change.0.to_vec();
        key.extend_from_slice(&landing.0);
        Ok(t.get(&key[..]).map_err(db)?.is_some())
    }

    /// Every landing whose LANDING frame carries `change`, on canon or not, in ascending hash
    /// order. It follows no replay.
    pub fn carriers(&self, change: &Hash) -> Result<Vec<Hash>, StoreError> {
        let r = self.view()?;
        let t = r.table(CARRIERS).map_err(db)?;
        let mut lo = change.0.to_vec();
        lo.extend_from_slice(&[0u8; 32]);
        let mut hi = change.0.to_vec();
        hi.extend_from_slice(&[0xffu8; 32]);
        let mut out = vec![];
        for item in t.range(&lo[..]..=&hi[..]).map_err(db)? {
            let (k, _) = item.map_err(db)?;
            out.push(hash_from(&k.value()[32..], "carriers key")?);
        }
        Ok(out)
    }

    /// The landing whose LANDING frame first carried `change` in log order, among those the log
    /// holds before `before` (all of them for None), on canon or not. A history reader's answer:
    /// what a landing carried as the log stood at its bound, whatever canon is now. It follows no
    /// replay: a replayed change has carriers of its own.
    pub fn first_carrier(
        &self,
        change: &Hash,
        before: Option<Location>,
    ) -> Result<Option<Hash>, StoreError> {
        let r = self.view()?;
        let t = r.table(CARRIERS).map_err(db)?;
        let typed = r.table(TYPED).map_err(db)?;
        let mut lo = change.0.to_vec();
        lo.extend_from_slice(&[0u8; 32]);
        let mut hi = change.0.to_vec();
        hi.extend_from_slice(&[0xffu8; 32]);
        let mut first: Option<(Location, Hash)> = None;
        for item in t.range(&lo[..]..=&hi[..]).map_err(db)? {
            let (k, _) = item.map_err(db)?;
            let landing = hash_from(&k.value()[32..], "carriers key")?;
            let Some(at) = typed
                .get(&typed_key(kinds::LANDING, &landing)[..])
                .map_err(db)?
                .map(|v| dec(v.value()))
                .transpose()?
            else {
                continue;
            };
            if before.is_some_and(|end| at >= end) {
                continue;
            }
            if first.is_none_or(|(f, _)| at < f) {
                first = Some((at, landing));
            }
        }
        Ok(first.map(|(_, l)| l))
    }

    /// Canon's head and every landed row as (change, landing), in change order, from one read:
    /// the rows that head gives, while a writer moves canon.
    pub(crate) fn canon_and_landed(&self) -> Result<CanonRows, StoreError> {
        let r = self.view()?;
        let head = r
            .table(REFS)
            .map_err(db)?
            .get(CANON_REF)
            .map_err(db)?
            .and_then(|v| canon_value(v.value()));
        let t = r.table(LANDED).map_err(db)?;
        let mut out = Vec::new();
        for item in t.iter().map_err(db)? {
            let (k, v) = item.map_err(db)?;
            out.push((
                hash_from(k.value(), "landed key")?,
                hash_from(v.value(), "landed entry")?,
            ));
        }
        Ok((head, out))
    }

    /// Test hook: overwrites the landed entry of `change` with raw bytes, so a test can damage it.
    #[doc(hidden)]
    pub fn set_landed_raw_for_tests(&self, change: &Hash, raw: &[u8]) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        {
            let mut t = w.open_table(LANDED).map_err(db)?;
            t.insert(&change.0[..], raw).map_err(db)?;
        }
        commit(w, true)
    }

    /// Test hook: removes the landed row of `change`, as an index whose rows follow another
    /// rule may lack it.
    #[doc(hidden)]
    pub fn remove_landed_for_tests(&self, change: &Hash) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        {
            let mut t = w.open_table(LANDED).map_err(db)?;
            t.remove(&change.0[..]).map_err(db)?;
        }
        commit(w, true)
    }

    /// Test hook: removes the landed rows' revision, as an index an earlier rdy wrote lacks it.
    #[doc(hidden)]
    pub fn forget_landed_revision_for_tests(&self) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        {
            let mut t = w.open_table(META).map_err(db)?;
            t.remove(LANDED_REVISION_KEY).map_err(db)?;
        }
        commit(w, true)
    }

    /// Test hook: sets the position the landed rows were last kept at, as an older rdy's write
    /// leaves it behind `indexed_upto`.
    #[doc(hidden)]
    pub fn set_landed_upto_for_tests(&self, upto: Location) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        {
            let mut t = w.open_table(META).map_err(db)?;
            t.insert(LANDED_UPTO_KEY, &enc(&upto)[..]).map_err(db)?;
        }
        commit(w, true)
    }

    /// Every table's rows, from one read transaction.
    #[doc(hidden)]
    /// Every table, `meta` and `diagrams` too, by name, each with its rows in key order, read
    /// in one transaction under this handle's overlay (a test hook).
    pub(crate) fn tables_for_tests(&self) -> Result<IndexTables, StoreError> {
        let r = self.view()?;
        let rows = |t: ViewTable<&'static [u8], &'static [u8]>| {
            let mut v = vec![];
            for item in t.iter().map_err(db)? {
                let (k, val) = item.map_err(db)?;
                v.push((k.value().to_vec(), val.value().to_vec()));
            }
            Ok::<_, StoreError>(v)
        };
        let mut out = BTreeMap::new();
        for t in Tbl::ALL {
            let v = match t.def() {
                Def::Bytes(def) => rows(r.table(def).map_err(db)?)?,
                Def::Text(def) => {
                    let mut v = vec![];
                    for item in r.table(def).map_err(db)?.iter().map_err(db)? {
                        let (k, val) = item.map_err(db)?;
                        v.push((k.value().as_bytes().to_vec(), val.value().to_vec()));
                    }
                    v
                }
            };
            out.insert(t.name().to_string(), v);
        }
        out.insert(
            DIAGRAMS.name().to_string(),
            rows(r.table(DIAGRAMS).map_err(db)?)?,
        );
        Ok(out)
    }

    pub fn dump(&self) -> Result<IndexDump, StoreError> {
        let r = self.view()?;
        let named = |def: TableDefinition<&'static str, &'static [u8]>| {
            let mut out = BTreeMap::new();
            for item in r.table(def).map_err(db)?.iter().map_err(db)? {
                let (k, v) = item.map_err(db)?;
                out.insert(k.value().as_bytes().to_vec(), v.value().to_vec());
            }
            Ok::<_, StoreError>(out)
        };
        let refs = named(REFS)?;
        let open_proposals = named(OPEN_PROPOSALS)?;
        Ok(IndexDump {
            objects: dump_table(&r, OBJECTS)?,
            typed: dump_table(&r, TYPED)?,
            producers: dump_table(&r, PRODUCERS)?,
            refs,
            view_ops: dump_table(&r, VIEW_OPS)?,
            landed: dump_table(&r, LANDED)?,
            landing_carries: dump_table(&r, LANDING_CARRIES)?,
            replays: dump_table(&r, REPLAYS)?,
            carriers: dump_table(&r, CARRIERS)?,
            deleters: dump_table(&r, DELETERS)?,
            open_tensions: dump_table(&r, OPEN_TENSIONS)?,
            open_suspects: dump_table(&r, OPEN_SUSPECTS)?,
            open_proposals,
            redaction_carriers: dump_table(&r, REDACTION_CARRIERS)?,
            redaction_items: dump_table(&r, REDACTION_ITEMS)?,
            redaction_objects: dump_table(&r, REDACTION_OBJECTS)?,
            redaction_applied: dump_table(&r, REDACTION_APPLIED)?,
            redaction_active: dump_table(&r, REDACTION_ACTIVE)?,
            redaction_spans: dump_table(&r, REDACTION_SPANS)?,
            redaction_carried_at: dump_table(&r, REDACTION_CARRIED_AT)?,
            signatures: dump_table(&r, SIGNATURES)?,
            plan_seals: dump_table(&r, PLAN_SEALS)?,
            plan_decisions: dump_table(&r, PLAN_DECISIONS)?,
            plan_deferrals: dump_table(&r, PLAN_DEFERRALS)?,
            plan_proposals: dump_table(&r, PLAN_PROPOSALS)?,
            assessment_proposals: dump_table(&r, ASSESSMENT_PROPOSALS)?,
            dispute_landings: dump_table(&r, DISPUTE_LANDINGS)?,
            dispute_resolutions: dump_table(&r, DISPUTE_RESOLUTIONS)?,
            holder_counts: dump_table(&r, HOLDER_COUNTS)?,
            landing_depths: dump_table(&r, LANDING_DEPTHS)?,
            landing_waits: dump_table(&r, LANDING_WAITS)?,
            snapshot_deltas: dump_table(&r, SNAPSHOT_DELTAS)?,
            first_briefed_change: r
                .table(META)
                .map_err(db)?
                .get(FIRST_BRIEFED_CHANGE_KEY)
                .map_err(db)?
                .map(|v| v.value().to_vec()),
        })
    }

    /// The capacity counts (TASK-2340): the distinct portable objects the index holds and the
    /// sum of their object links ([`HOLDER_COUNTS`]).
    pub fn holder_counts(&self) -> Result<(u64, u64), StoreError> {
        let r = self.view()?;
        let t = r.table(HOLDER_COUNTS).map_err(db)?;
        let get = |key: &[u8]| -> Result<u64, StoreError> {
            t.get(key)
                .map_err(db)?
                .map(|v| u64_from(v.value()))
                .transpose()
                .map(|v| v.unwrap_or(0))
        };
        Ok((get(OBJECTS_COUNT_KEY)?, get(EDGES_COUNT_KEY)?))
    }

    /// The capacity counts ([`Index::holder_counts`]) as the holder check of a store with
    /// `features` counts them: under `snapshot_delta` a landing's `state` is no link, and no
    /// SNAPSHOT is reached through one, so each counts zero objects and links.
    pub fn holder_counts_under(
        &self,
        features: &crate::format::StoreFeatures,
    ) -> Result<(u64, u64), StoreError> {
        let r = self.view()?;
        let t = r.table(HOLDER_COUNTS).map_err(db)?;
        let get = |key: &[u8]| -> Result<u64, StoreError> {
            t.get(key)
                .map_err(db)?
                .map(|v| u64_from(v.value()))
                .transpose()
                .map(|v| v.unwrap_or(0))
        };
        let (objects, edges) = (get(OBJECTS_COUNT_KEY)?, get(EDGES_COUNT_KEY)?);
        if !features.has(crate::format::FEATURE_SNAPSHOT_DELTA) {
            return Ok((objects, edges));
        }
        let off = get(SNAPSHOT_EDGES_KEY)?.saturating_add(get(STATE_EDGES_KEY)?);
        Ok((
            objects.saturating_sub(get(SNAPSHOT_OBJECTS_KEY)?),
            edges.saturating_sub(off),
        ))
    }

    /// The chain depth of `landing` ([`LANDING_DEPTHS`]), if the index holds it and its whole
    /// chain.
    pub fn landing_depth(&self, landing: &Hash) -> Result<Option<u64>, StoreError> {
        let r = self.view()?;
        let t = r.table(LANDING_DEPTHS).map_err(db)?;
        t.get(&landing.0[..])
            .map_err(db)?
            .map(|v| u64_from(v.value()))
            .transpose()
    }

    /// Whether held landings await this landing's depth. A batch introducing it must account
    /// for those descendants before treating its own depths as the holder's maximum.
    pub(crate) fn landing_has_waits(&self, landing: &Hash) -> Result<bool, StoreError> {
        let r = self.view()?;
        let t = r.table(LANDING_WAITS).map_err(db)?;
        let mut hi = [0xFFu8; 65];
        hi[..32].copy_from_slice(&landing.0);
        Ok(t.range(&landing.0[..]..&hi[..])
            .map_err(db)?
            .next()
            .transpose()
            .map_err(db)?
            .is_some())
    }

    /// The snapshot delta of `landing` and its location, if one is indexed ([`SNAPSHOT_DELTAS`]).
    pub fn snapshot_delta(&self, landing: &Hash) -> Result<Option<(Hash, Location)>, StoreError> {
        snapshot_delta_in(&self.view()?, landing)
    }

    /// The seal of `landing` and its location, if one is indexed.
    pub(crate) fn plan_seal(&self, landing: &Hash) -> Result<Option<(Hash, Location)>, StoreError> {
        plan_seal_in(&self.view()?, landing)
    }

    /// The bound plan of proposal version `proposal` and its location, if one is indexed.
    pub(crate) fn plan_proposal(
        &self,
        proposal: &Hash,
    ) -> Result<Option<(Hash, Location)>, StoreError> {
        let r = self.view()?;
        let t = r.table(PLAN_PROPOSALS).map_err(db)?;
        match t.get(&proposal.0[..]).map_err(db)? {
            Some(v) => Ok(Some(hash_at_from(v.value(), "plan proposal entry")?)),
            None => Ok(None),
        }
    }

    /// The newest assessment of proposal version `proposal` whose frame lies before `end`.
    pub(crate) fn assessment_proposal(
        &self,
        proposal: &Hash,
        end: Location,
    ) -> Result<Option<Hash>, StoreError> {
        let r = self.view()?;
        let t = r.table(ASSESSMENT_PROPOSALS).map_err(db)?;
        let from = version_at_key(
            proposal,
            &Location {
                segment: 0,
                offset: 0,
            },
        );
        let to = version_at_key(proposal, &end);
        match t.range(&from[..]..&to[..]).map_err(db)?.next_back() {
            Some(item) => {
                let (_, v) = item.map_err(db)?;
                Ok(Some(hash_from(v.value(), "assessment proposal entry")?))
            }
            None => Ok(None),
        }
    }

    /// The rows of `def` keyed by `subject` (a hash, then a location) whose location lies before
    /// `end`, in log order: each row's value hash. At most `max` are read.
    fn rows_of(
        &self,
        def: TableDefinition<&'static [u8], &'static [u8]>,
        subject: &Hash,
        end: Location,
        max: usize,
        what: &str,
    ) -> Result<Vec<Hash>, StoreError> {
        let r = self.view()?;
        let t = r.table(def).map_err(db)?;
        let from = hash_at_value(
            subject,
            &Location {
                segment: 0,
                offset: 0,
            },
        );
        let to = hash_at_value(subject, &end);
        let mut out = vec![];
        for item in t.range(&from[..]..&to[..]).map_err(db)?.take(max) {
            let (_, v) = item.map_err(db)?;
            out.push(hash_from(v.value(), what)?);
        }
        Ok(out)
    }

    /// The disputes of `landing` whose frames lie before `end`, in log order.
    pub(crate) fn landing_disputes(
        &self,
        landing: &Hash,
        end: Location,
    ) -> Result<Vec<Hash>, StoreError> {
        self.rows_of(
            DISPUTE_LANDINGS,
            landing,
            end,
            usize::MAX,
            "dispute landing entry",
        )
    }

    /// The first resolution of `dispute` whose frame lies before `end`.
    pub(crate) fn dispute_resolution(
        &self,
        dispute: &Hash,
        end: Location,
    ) -> Result<Option<Hash>, StoreError> {
        Ok(self
            .rows_of(
                DISPUTE_RESOLUTIONS,
                dispute,
                end,
                1,
                "dispute resolution entry",
            )?
            .pop())
    }

    /// The first `max` disputes whose frames lie before `end`, in log order, and how many more
    /// there are: one read of the dispute table, holding at most `max` rows.
    pub(crate) fn disputes_before(
        &self,
        end: Location,
        max: usize,
    ) -> Result<(Vec<Hash>, usize), StoreError> {
        let r = self.view()?;
        let mut kept: BTreeMap<Location, Hash> = BTreeMap::new();
        let mut omitted = 0usize;
        for item in r.table(DISPUTE_LANDINGS).map_err(db)?.iter().map_err(db)? {
            let (k, v) = item.map_err(db)?;
            let (_, at) = hash_at_from(k.value(), "dispute landing key")?;
            if at >= end {
                continue;
            }
            kept.insert(at, hash_from(v.value(), "dispute landing entry")?);
            if kept.len() > max {
                kept.pop_last();
                omitted += 1;
            }
        }
        Ok((kept.into_values().collect(), omitted))
    }

    /// Every row of the two dispute tables, decoded: (landing, the dispute's location) -> the
    /// dispute, and (dispute, the resolution's location) -> the resolution.
    pub(crate) fn dispute_rows(&self) -> Result<DisputeRows, StoreError> {
        let r = self.view()?;
        let rows = |def: TableDefinition<&'static [u8], &'static [u8]>, what: &str| {
            let mut out = BTreeMap::new();
            for item in r.table(def).map_err(db)?.iter().map_err(db)? {
                let (k, v) = item.map_err(db)?;
                out.insert(hash_at_from(k.value(), what)?, hash_from(v.value(), what)?);
            }
            Ok::<_, StoreError>(out)
        };
        Ok(DisputeRows {
            disputes: rows(DISPUTE_LANDINGS, "dispute landing entry")?,
            resolutions: rows(DISPUTE_RESOLUTIONS, "dispute resolution entry")?,
        })
    }

    /// The location of the log's first CHANGE whose links record a briefing, if one is indexed.
    pub(crate) fn first_briefed_change(&self) -> Result<Option<Location>, StoreError> {
        let r = self.view()?;
        let t = r.table(META).map_err(db)?;
        match t.get(FIRST_BRIEFED_CHANGE_KEY).map_err(db)? {
            Some(v) => Ok(Some(dec(v.value())?)),
            None => Ok(None),
        }
    }

    /// Every row of the assessment table, decoded: (version, the assessment's location) -> the
    /// assessment.
    pub(crate) fn assessment_rows(&self) -> Result<BTreeMap<(Hash, Location), Hash>, StoreError> {
        let r = self.view()?;
        let mut out = BTreeMap::new();
        for item in r
            .table(ASSESSMENT_PROPOSALS)
            .map_err(db)?
            .iter()
            .map_err(db)?
        {
            let (k, v) = item.map_err(db)?;
            out.insert(
                hash_at_from(k.value(), "assessment proposal key")?,
                hash_from(v.value(), "assessment proposal entry")?,
            );
        }
        Ok(out)
    }

    /// The seals that name `decision`, each with its own location, in landing order.
    pub(crate) fn plan_decision_rows(
        &self,
        decision: &BlockId,
    ) -> Result<Vec<(Hash, Location)>, StoreError> {
        let r = self.view()?;
        let t = r.table(PLAN_DECISIONS).map_err(db)?;
        let prefix = name_prefix(decision.as_str());
        let mut out = vec![];
        for item in t.range(&prefix[..]..).map_err(db)? {
            let (k, v) = item.map_err(db)?;
            if !k.value().starts_with(&prefix) {
                break;
            }
            // a longer id that starts with this one and a 0x00 byte sorts among these keys
            if k.value().len() == prefix.len() + 12 {
                out.push(hash_at_from(v.value(), "plan decision entry")?);
            }
        }
        Ok(out)
    }

    /// The deferral row of (`block`, `cause`), if one is indexed.
    pub(crate) fn deferral_row(
        &self,
        block: &BlockId,
        cause: &BlockId,
    ) -> Result<Option<crate::plan::DeferralRow>, StoreError> {
        let r = self.view()?;
        let t = r.table(PLAN_DEFERRALS).map_err(db)?;
        match t.get(&pair_key(block, cause)[..]).map_err(db)? {
            Some(v) => Ok(Some(deferral_from(v.value())?)),
            None => Ok(None),
        }
    }

    /// Every row of the four plan tables, decoded, from one read transaction.
    pub(crate) fn plan_rows(&self) -> Result<crate::plan::PlanRows, StoreError> {
        let r = self.view()?;
        let mut out = crate::plan::PlanRows::default();
        for item in r.table(PLAN_SEALS).map_err(db)?.iter().map_err(db)? {
            let (k, v) = item.map_err(db)?;
            out.seals.insert(
                hash_from(k.value(), "plan seal entry")?,
                hash_at_from(v.value(), "plan seal entry")?,
            );
        }
        for item in r.table(PLAN_DECISIONS).map_err(db)?.iter().map_err(db)? {
            let (k, v) = item.map_err(db)?;
            let key = k.value();
            let bad = || StoreError::Decode("plan decision entry holds a damaged key".into());
            let split = key.len().checked_sub(13).ok_or_else(bad)?;
            if key[split] != 0 {
                return Err(bad());
            }
            let id = std::str::from_utf8(&key[..split])
                .ok()
                .and_then(|s| BlockId::from_string(s.to_string()))
                .ok_or_else(bad)?;
            out.decisions.insert(
                (id, loc_from(&key[split + 1..], "plan decision entry")?),
                hash_at_from(v.value(), "plan decision entry")?,
            );
        }
        for item in r.table(PLAN_DEFERRALS).map_err(db)?.iter().map_err(db)? {
            let (k, v) = item.map_err(db)?;
            out.deferrals
                .insert(pair_from(k.value())?, deferral_from(v.value())?);
        }
        for item in r.table(PLAN_PROPOSALS).map_err(db)?.iter().map_err(db)? {
            let (k, v) = item.map_err(db)?;
            out.proposals.insert(
                hash_from(k.value(), "plan proposal entry")?,
                hash_at_from(v.value(), "plan proposal entry")?,
            );
        }
        Ok(out)
    }

    /// The signatures of `subject`, in ascending hash order: at most `cap`. Reading one more
    /// entry stops the read with `signing input exceeds {cap} signatures per subject`.
    pub fn signatures_of(&self, subject: &Hash, cap: usize) -> Result<Vec<Hash>, StoreError> {
        let r = self.view()?;
        let t = r.table(SIGNATURES).map_err(db)?;
        let mut out = vec![];
        for item in t.range(&subject.0[..]..).map_err(db)? {
            let (k, _) = item.map_err(db)?;
            let key = k.value();
            if !key.starts_with(&subject.0) {
                break;
            }
            if out.len() == cap {
                return Err(crate::signature::over_per_subject());
            }
            out.push(signature_from(key)?.1);
        }
        Ok(out)
    }

    /// The signatures of `subject` whose frame lies before `end`, in ascending hash order: at
    /// most `cap`, counted among those only. A frame at or after `end` (a batch that is still
    /// open, or one sealed after the state that asks) is left out. Both tables are read in one
    /// transaction. A signature entry with no typed frame entry is `NotFound`, as reading the
    /// record would be.
    pub fn signatures_before(
        &self,
        subject: &Hash,
        cap: usize,
        end: Location,
    ) -> Result<Vec<Hash>, StoreError> {
        signatures_before_in(&self.view()?, subject, cap, end)
    }

    /// Calls `f` with the hash of every signature, in subject then hash order, from one read
    /// transaction; nothing is collected.
    pub fn for_each_signature(
        &self,
        f: &mut dyn FnMut(Hash) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let r = self.view()?;
        let t = r.table(SIGNATURES).map_err(db)?;
        for item in t.iter().map_err(db)? {
            let (k, _) = item.map_err(db)?;
            f(signature_from(k.value())?.1)?;
        }
        Ok(())
    }

    /// Whether the signature table holds exactly one row per stored SIGNATURE object, read in one
    /// read transaction, so a live writer's new signature is not a false failure (rdr1).
    /// `subject_of` reads each object's subject; its error stops the check.
    pub fn signature_rows_match(
        &self,
        subject_of: &mut dyn FnMut(Hash) -> Result<Hash, StoreError>,
    ) -> Result<bool, StoreError> {
        let r = self.view()?;
        let typed = r.table(TYPED).map_err(db)?;
        let rows = r.table(SIGNATURES).map_err(db)?;
        let mut n: u64 = 0;
        for item in typed.iter().map_err(db)? {
            let (k, _) = item.map_err(db)?;
            let key = k.value();
            if key.len() != 33 || key[32] != crate::kinds::SIGNATURE {
                continue;
            }
            let h = hash_from(&key[..32], "typed entry")?;
            let subject = subject_of(h)?;
            if rows
                .get(&signature_key(&subject, &h)[..])
                .map_err(db)?
                .is_none()
            {
                return Ok(false);
            }
            n += 1;
        }
        Ok(rows.len().map_err(db)? == n)
    }

    /// Drops the signature table in a durable commit (`Store::drop_signature_table_for_tests`).
    pub(crate) fn drop_signature_table_for_tests(&self) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        w.delete_table(SIGNATURES).map_err(db)?;
        commit(w, true)?;
        Ok(())
    }

    /// Overwrites this index's file, which `path` names now, with zeros once the index is closed
    /// (D-6H0ZX). A removal sets it on the index it replaces. The file first gets a second name,
    /// `index.redb.erase` (or `index.redb.erase-<n>` while that is taken), and the directory is
    /// synced, so the file stays reachable until it is zeroed: a kill before that leaves the
    /// name, and the next open zeroes the file. A file with more than one link is not rdy's own
    /// copy: it is not zeroed, the store logs it, and this returns false.
    pub(crate) fn erase_on_close(&self, path: &Path) -> Result<bool, StoreError> {
        let file =
            crate::pio::open_no_follow(std::fs::OpenOptions::new().read(true).write(true), path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(StoreError::Io(std::io::Error::other(format!(
                "{} is not a regular file",
                path.display()
            ))));
        }
        let links = crate::fileid::links_of(&file, path)?;
        if links != 1 {
            crate::notice(&format!(
                "rdy: the replaced index file {} has more than one link ({links}), so it was not zeroed",
                path.display()
            ));
            return Ok(false);
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        let base = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("index.redb");
        let id = crate::fileid::FileId::of_open(&file, path)?;
        let mut kept = None;
        for n in 0u32.. {
            let name = if n == 0 {
                format!("{base}{ERASE_SUFFIX}")
            } else {
                format!("{base}{ERASE_SUFFIX}-{n}")
            };
            let at = dir.join(name);
            match std::fs::hard_link(path, &at) {
                Ok(()) => {
                    kept = Some(at);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let kept = kept.expect("u32 suffixes exhausted");
        // the name must reach the file the handle holds, never one swapped in since
        if crate::fileid::FileId::lstat(&kept).ok() != Some(id) {
            let _ = std::fs::remove_file(&kept);
            return Err(StoreError::Io(std::io::Error::other(format!(
                "{} changed while it was kept for zeroing",
                path.display()
            ))));
        }
        crate::fsutil::sync_dir(dir)?;
        *self.core.eraser.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Doomed {
            file,
            kept,
            id,
            former: path.to_path_buf(),
        });
        Ok(true)
    }

    /// Closes the index and then overwrites its file with zeros, if [`Index::erase_on_close`]
    /// set one: the error of the zero write or its sync.
    pub(crate) fn close_and_erase(self) -> Result<(), StoreError> {
        // an overlay reader still holds the database: the last handle to drop closes it, and the
        // eraser's drop zeroes the file then, as for any reader that outlives a removal
        let Ok(core) = Arc::try_unwrap(self.core) else {
            return Ok(());
        };
        let IndexCore { db, eraser, .. } = core;
        drop(db);
        eraser.erase().map_err(|e| StoreError::Io(e.error))
    }

    /// Whether this index applied a redaction apply since it was built from the log's start
    /// (`erase_due` in `meta`): its file may then hold text the removal erased, such as a cached
    /// drawing (D-6H0ZX; ruling task-7 Round 2, F3).
    pub(crate) fn erase_due(&self) -> Result<bool, StoreError> {
        let r = self.view()?;
        let meta = r.table(META).map_err(db)?;
        Ok(meta.get(ERASE_DUE_KEY).map_err(db)?.is_some())
    }

    /// Removes the `erase_due` mark in a commit that is not durable: an index built from the
    /// log's start holds nothing a removal erased. With `new_file` (a reindex's new index, whose
    /// diagram table is empty), the diagram cache's count is set to 0 in the same commit. The
    /// caller's next checkpoint keeps it.
    pub(crate) fn clear_erase_due(&self, new_file: bool) -> Result<(), StoreError> {
        let mut w = self.begin_write()?;
        w.set_durability(Durability::None).map_err(db)?;
        {
            let mut meta = w.open_table(META).map_err(db)?;
            meta.remove(ERASE_DUE_KEY).map_err(db)?;
            if new_file {
                meta.insert(DIAGRAM_COUNT_KEY, &0u64.to_le_bytes()[..])
                    .map_err(db)?;
            }
        }
        commit(w, false)?;
        Ok(())
    }

    /// Drops the diagram table and its `meta` count in a durable commit, as an index written
    /// before the diagram cache has neither (a test hook).
    #[cfg(test)]
    #[doc(hidden)]
    pub(crate) fn drop_diagram_table_for_tests(&self) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        w.delete_table(DIAGRAMS).map_err(db)?;
        w.open_table(META)
            .map_err(db)?
            .remove(DIAGRAM_COUNT_KEY)
            .map_err(db)?;
        commit(w, true)?;
        Ok(())
    }

    /// Writes one raw `meta` value in a durable commit (a test hook).
    #[cfg(test)]
    pub(crate) fn set_meta_for_tests(&self, key: &str, value: &[u8]) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        w.open_table(META)
            .map_err(db)?
            .insert(key, value)
            .map_err(db)?;
        commit(w, true)?;
        Ok(())
    }

    /// The cached drawing under `key`, as stored (D-XM8MP; `diagram_cache` decodes it). One
    /// read transaction.
    pub(crate) fn diagram(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let r = self.view()?;
        let t = r.table(DIAGRAMS).map_err(db)?;
        Ok(t.get(key).map_err(db)?.map(|v| v.value().to_vec()))
    }

    /// Puts the drawing `value` under `key` in one commit that is not durable, as `apply` is
    /// (D-XM8MP). The table holds at most `cap` counted bytes (key, value and 64 per row): a row
    /// over `cap` alone stores nothing, and a put that would pass `cap`, or that finds a `meta`
    /// count not 8 bytes long, first empties the table in the same commit. A replaced key's old
    /// row is subtracted first; every sum saturates.
    pub(crate) fn put_diagram(&self, key: &[u8], value: &[u8], cap: u64) -> Result<(), StoreError> {
        let row = diagram_row_bytes(key, value);
        // an overlay reader writes nothing, not even a cached drawing
        if row > cap || self.overlay.is_some() {
            return Ok(());
        }
        let mut w = self.begin_write()?;
        w.set_durability(Durability::None).map_err(db)?;
        let kept = {
            let meta = w.open_table(META).map_err(db)?;
            let t = w.open_table(DIAGRAMS).map_err(db)?;
            let old = t
                .get(key)
                .map_err(db)?
                .map_or(0, |v| diagram_row_bytes(key, v.value()));
            diagram_count(&meta)?
                .map(|c| c.saturating_sub(old))
                .filter(|base| base.saturating_add(row) <= cap)
        };
        let count = match kept {
            Some(base) => base.saturating_add(row),
            None => {
                // full: the whole table goes, in this commit, never row by row
                w.delete_table(DIAGRAMS).map_err(db)?;
                row
            }
        };
        {
            let mut t = w.open_table(DIAGRAMS).map_err(db)?;
            t.insert(key, value).map_err(db)?;
            let mut meta = w.open_table(META).map_err(db)?;
            meta.insert(DIAGRAM_COUNT_KEY, &count.to_le_bytes()[..])
                .map_err(db)?;
        }
        commit(w, false)?;
        Ok(())
    }

    /// The diagram cache's rows, and its `meta` count (None when the key is missing or not 8
    /// bytes long).
    pub(crate) fn diagram_counts(&self) -> Result<(usize, Option<u64>), StoreError> {
        let r = self.view()?;
        let rows = r.table(DIAGRAMS).map_err(db)?.len().map_err(db)?;
        let meta = r.table(META).map_err(db)?;
        let count = meta
            .get(DIAGRAM_COUNT_KEY)
            .map_err(db)?
            .and_then(|v| <[u8; 8]>::try_from(v.value()).ok())
            .map(u64::from_le_bytes);
        Ok((usize::try_from(rows).unwrap_or(usize::MAX), count))
    }

    /// Empties the diagram cache and sets its count to 0 in one durable commit (D-XM8MP, rule
    /// 13a: an open after an unclean shutdown).
    pub(crate) fn clear_diagrams(&self) -> Result<(), StoreError> {
        let mut w = self.begin_write()?;
        w.set_durability(Durability::Immediate).map_err(db)?;
        w.delete_table(DIAGRAMS).map_err(db)?;
        {
            w.open_table(DIAGRAMS).map_err(db)?;
            let mut meta = w.open_table(META).map_err(db)?;
            meta.insert(DIAGRAM_COUNT_KEY, &0u64.to_le_bytes()[..])
                .map_err(db)?;
        }
        commit(w, true)?;
        Ok(())
    }

    /// The open tensions: (id, the record that opened it), in id order.
    pub fn open_tensions(&self) -> Result<Vec<(Hash, Hash)>, StoreError> {
        self.open_rows(OPEN_TENSIONS, "open tension entry")
    }

    /// The open suspects: (suspect key, the record that made it new), in key order.
    pub fn open_suspects(&self) -> Result<Vec<(Hash, Hash)>, StoreError> {
        self.open_rows(OPEN_SUSPECTS, "open suspect entry")
    }

    fn open_rows(
        &self,
        def: TableDefinition<&'static [u8], &'static [u8]>,
        what: &str,
    ) -> Result<Vec<(Hash, Hash)>, StoreError> {
        let r = self.view()?;
        let t = r.table(def).map_err(db)?;
        let mut out = vec![];
        for item in t.iter().map_err(db)? {
            let (k, v) = item.map_err(db)?;
            out.push((hash_from(k.value(), what)?, hash_from(v.value(), what)?));
        }
        Ok(out)
    }

    /// Writes one raw `producers` row in a durable commit. No store path calls it: it is the test
    /// hook that damages the index (a key that is not a version and a change).
    #[doc(hidden)]
    pub fn put_raw_producer_for_tests(&self, key: &[u8]) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        {
            let mut t = w.open_table(PRODUCERS).map_err(db)?;
            t.insert(key, &[][..]).map_err(db)?;
        }
        commit(w, true)?;
        Ok(())
    }

    /// An empty index in memory, for deriving the redaction rows a log's records give
    /// (`Store::redaction_index_matches`). Nothing is written to disk.
    pub(crate) fn in_memory() -> Result<Index, StoreError> {
        let database = capped_builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(db)?;
        Index::with_tables(database)
    }

    /// The rows of the seven redaction tables, from one read transaction: carriers, items,
    /// objects, applied, active, spans, carried places.
    pub(crate) fn redaction_rows(&self) -> Result<RedactionRows, StoreError> {
        let r = self.view()?;
        Ok([
            dump_table(&r, REDACTION_CARRIERS)?,
            dump_table(&r, REDACTION_ITEMS)?,
            dump_table(&r, REDACTION_OBJECTS)?,
            dump_table(&r, REDACTION_APPLIED)?,
            dump_table(&r, REDACTION_ACTIVE)?,
            dump_table(&r, REDACTION_SPANS)?,
            dump_table(&r, REDACTION_CARRIED_AT)?,
        ])
    }

    /// Writes a forged active span and mask row (an apply the log does not hold) in a durable
    /// commit. No store path calls it: it is the test hook that forges an authorization in the
    /// index, which the next open must not trust.
    #[doc(hidden)]
    pub fn forge_active_span_for_tests(
        &self,
        span: &RedactedSpan,
        apply: &Hash,
        request: &Hash,
    ) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        {
            let mut spans = w.open_table(REDACTION_SPANS).map_err(db)?;
            let mut v = Vec::with_capacity(64 + 69);
            v.extend_from_slice(&apply.0);
            v.extend_from_slice(&request.0);
            v.extend_from_slice(&span_value(span));
            spans.insert(&loc_key(&span.loc)[..], &v[..]).map_err(db)?;
            let mut active = w.open_table(REDACTION_ACTIVE).map_err(db)?;
            let mut v = Vec::with_capacity(76);
            v.extend_from_slice(&request.0);
            v.extend_from_slice(&apply.0);
            v.extend_from_slice(&loc_key(&span.loc));
            active
                .insert(&typed_key(span.kind, &span.hash)[..], &v[..])
                .map_err(db)?;
        }
        commit(w, true)?;
        self.core.redacted.store(true, Ordering::Release);
        Ok(())
    }

    /// Empties the applied, active, span and carried-place tables in a durable commit. No store
    /// path calls it: it is the test hook of an index that forgot the log's authorization.
    #[doc(hidden)]
    pub fn clear_redaction_rows_for_tests(&self) -> Result<(), StoreError> {
        let w = self.begin_write()?;
        for def in [
            REDACTION_APPLIED,
            REDACTION_ACTIVE,
            REDACTION_SPANS,
            REDACTION_CARRIED_AT,
        ] {
            w.delete_table(def).map_err(db)?;
            w.open_table(def).map_err(db)?;
        }
        commit(w, true)?;
        self.core.redacted.store(false, Ordering::Release);
        Ok(())
    }

    /// Whether the active redaction mask may hold a row (see `Index::redacted`).
    pub fn any_redaction_active(&self) -> bool {
        self.core.redacted.load(Ordering::Acquire)
    }

    /// Every active mask row of `kind`, as (object hash, row), in ascending hash order: one read
    /// of the active mask, and none when it is empty.
    pub fn redaction_active_of(&self, kind: u8) -> Result<Vec<(Hash, ActiveObject)>, StoreError> {
        if !self.any_redaction_active() {
            return Ok(vec![]);
        }
        let r = self.view()?;
        let t = r.table(REDACTION_ACTIVE).map_err(db)?;
        let mut out = vec![];
        for item in t.iter().map_err(db)? {
            let (k, v) = item.map_err(db)?;
            let key = k.value();
            if key.len() != 33 {
                return Err(StoreError::Decode("redaction active entry".into()));
            }
            if key[32] == kind {
                out.push((
                    hash_from(&key[..32], "redaction active entry")?,
                    active_object_from(v.value())?,
                ));
            }
        }
        Ok(out)
    }

    /// The request logged for carrier change `carrier`, if one was.
    pub fn redaction_carrier(&self, carrier: &Hash) -> Result<Option<Hash>, StoreError> {
        redaction_carrier_in(&self.view()?, carrier)
    }

    /// The active mask's row for the object of `kind` with hash `h`.
    pub fn redaction_active(&self, kind: u8, h: &Hash) -> Result<Option<ActiveObject>, StoreError> {
        if !self.any_redaction_active() {
            return Ok(None);
        }
        let r = self.view()?;
        let t = r.table(REDACTION_ACTIVE).map_err(db)?;
        match t.get(&typed_key(kind, h)[..]).map_err(db)? {
            Some(v) => Ok(Some(active_object_from(v.value())?)),
            None => Ok(None),
        }
    }

    /// Of `hashes`, the first that the active mask holds under any kind, with the request that
    /// removed it (of several kinds, the lowest kind byte's): one read transaction, and none when
    /// the mask is empty.
    pub fn redaction_active_hit(
        &self,
        hashes: &[Hash],
    ) -> Result<Option<(Hash, Hash)>, StoreError> {
        if hashes.is_empty() || !self.any_redaction_active() {
            return Ok(None);
        }
        let r = self.view()?;
        let t = r.table(REDACTION_ACTIVE).map_err(db)?;
        for h in hashes {
            let lo = typed_key(0, h);
            let hi = typed_key(u8::MAX, h);
            if let Some(item) = t.range(&lo[..]..=&hi[..]).map_err(db)?.next() {
                let (_, v) = item.map_err(db)?;
                return Ok(Some((*h, active_object_from(v.value())?.request)));
            }
        }
        Ok(None)
    }

    /// The active spans of frames in `[from, upto)`, by location.
    pub fn redaction_spans_in(
        &self,
        from: Location,
        upto: Location,
    ) -> Result<BTreeMap<Location, ActiveSpan>, StoreError> {
        let mut out = BTreeMap::new();
        if from >= upto || !self.any_redaction_active() {
            return Ok(out);
        }
        let r = self.view()?;
        let t = r.table(REDACTION_SPANS).map_err(db)?;
        let (lo, hi) = (loc_key(&from), loc_key(&upto));
        for item in t.range(&lo[..]..&hi[..]).map_err(db)? {
            let (k, v) = item.map_err(db)?;
            let at = loc_from(k.value(), "redaction span entry")?;
            let row = span_row_from(at, v.value())?;
            if row.masks() {
                out.insert(at, row.active);
            }
        }
        Ok(out)
    }

    /// The active span of the frame at `loc`, if the mask holds it (a `held: true` carried row
    /// masks nothing).
    pub fn redaction_span_at(&self, loc: &Location) -> Result<Option<ActiveSpan>, StoreError> {
        if !self.any_redaction_active() {
            return Ok(None);
        }
        Ok(self
            .redaction_span_row_at(loc)?
            .filter(SpanRow::masks)
            .map(|r| r.active))
    }

    /// The `redaction_spans` row of the frame at `loc`, masking or not.
    pub(crate) fn redaction_span_row_at(
        &self,
        loc: &Location,
    ) -> Result<Option<SpanRow>, StoreError> {
        redaction_span_row_at_in(&self.view()?, loc)
    }

    /// The requests that name the object of `kind` with hash `h`, applied or not, ascending.
    pub fn redaction_requests_naming(&self, kind: u8, h: &Hash) -> Result<Vec<Hash>, StoreError> {
        redaction_requests_naming_in(&self.view()?, kind, h)
    }

    /// Request `request`'s items: the objects it removes or names (kind, hash, residue), and the
    /// frame payloads it removes, in log order.
    #[allow(clippy::type_complexity)]
    pub fn redaction_request_items(
        &self,
        request: &Hash,
    ) -> Result<(Vec<(u8, Hash, Option<Hash>)>, Vec<RedactedSpan>), StoreError> {
        let r = self.view()?;
        let t = r.table(REDACTION_ITEMS).map_err(db)?;
        let (lo, mid, hi) = (
            item_prefix(request, 0),
            item_prefix(request, 1),
            item_prefix(request, 2),
        );
        let mut objects = vec![];
        for item in t.range(&lo[..]..&mid[..]).map_err(db)? {
            let (k, v) = item.map_err(db)?;
            let k = k.value();
            objects.push((
                k[33],
                hash_from(&k[34..], "redaction item")?,
                residue_from(v.value(), "redaction item")?,
            ));
        }
        let mut spans = vec![];
        for item in t.range(&mid[..]..&hi[..]).map_err(db)? {
            let (k, v) = item.map_err(db)?;
            let at = loc_from(&k.value()[33..], "redaction item")?;
            spans.push(span_from(at, v.value(), "redaction item")?);
        }
        Ok((objects, spans))
    }

    /// The apply record that activated request `request`, and its location, if one has.
    pub fn redaction_applied(
        &self,
        request: &Hash,
    ) -> Result<Option<(Hash, Location)>, StoreError> {
        redaction_applied_in(&self.view()?, request)
    }

    pub fn get_ref(&self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        get_ref_in(&self.view()?, name)
    }

    pub fn refs_with_prefix(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        let r = self.view()?;
        let t = r.table(REFS).map_err(db)?;
        let mut out = vec![];
        for item in t.range(prefix..).map_err(db)? {
            let (k, v) = item.map_err(db)?;
            if !k.value().starts_with(prefix) {
                break;
            }
            out.push((k.value().to_string(), v.value().to_vec()));
        }
        Ok(out)
    }

    /// The `open/<view>` refs that name an open proposal, with their values, by name: the refs
    /// `refs_with_prefix("open/")` gives less the empty ones, read from [`OPEN_PROPOSALS`], so
    /// the cost follows the open proposals, not every view that ever proposed.
    pub fn open_proposal_refs(&self) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        let r = self.view()?;
        let t = r.table(OPEN_PROPOSALS).map_err(db)?;
        let mut out = vec![];
        for item in t.iter().map_err(db)? {
            let (k, v) = item.map_err(db)?;
            out.push((k.value().to_string(), v.value().to_vec()));
        }
        Ok(out)
    }

    /// Whether [`OPEN_PROPOSALS`] holds exactly the `open/` refs whose value is not empty, both
    /// read in one read transaction: a writer that proposes or lands between two reads would
    /// make a sound index look damaged (rdr1).
    pub fn open_proposals_match_refs(&self) -> Result<bool, StoreError> {
        let r = self.view()?;
        let refs = r.table(REFS).map_err(db)?;
        let mut named = vec![];
        for item in refs.range(OPEN_PREFIX..).map_err(db)? {
            let (k, v) = item.map_err(db)?;
            if !k.value().starts_with(OPEN_PREFIX) {
                break;
            }
            if !v.value().is_empty() {
                named.push((k.value().to_string(), v.value().to_vec()));
            }
        }
        let open = r.table(OPEN_PROPOSALS).map_err(db)?;
        let mut table = vec![];
        for item in open.iter().map_err(db)? {
            let (k, v) = item.map_err(db)?;
            table.push((k.value().to_string(), v.value().to_vec()));
        }
        Ok(named == table)
    }

    /// How many refs start with `prefix`, counted without reading their values.
    pub fn count_refs(&self, prefix: &str) -> Result<usize, StoreError> {
        let r = self.view()?;
        let t = r.table(REFS).map_err(db)?;
        let mut n = 0;
        for item in t.range(prefix..).map_err(db)? {
            let (k, _) = item.map_err(db)?;
            if !k.value().starts_with(prefix) {
                break;
            }
            n += 1;
        }
        Ok(n)
    }

    /// Whether the capacity counts are behind the log ([`COUNTS_UPTO_KEY`]): `counts_upto` is
    /// missing or differs from `indexed_upto`, as an older rdy that wrote to the store leaves
    /// them (known issue 2309). The store's open then rebuilds the index from the log; the index
    /// is not damaged, so its `indexed_upto` is still the log's floor.
    pub fn counts_behind(&self) -> Result<bool, StoreError> {
        let r = self.view()?;
        let t = r.table(META).map_err(db)?;
        let at = |key: &str| -> Result<Option<Vec<u8>>, StoreError> {
            Ok(t.get(key).map_err(db)?.map(|v| v.value().to_vec()))
        };
        Ok(at("indexed_upto")? != at(COUNTS_UPTO_KEY)?)
    }

    /// Whether the landed rows are behind the log ([`LANDED_UPTO_KEY`]): `landed_upto` is
    /// missing or differs from `indexed_upto`, as an older rdy that wrote to the store leaves
    /// them, with rows by its own rule. The store's open then rebuilds the index from the log,
    /// as it does for counts behind ([`Index::counts_behind`]).
    pub fn landed_behind(&self) -> Result<bool, StoreError> {
        let r = self.view()?;
        let t = r.table(META).map_err(db)?;
        let at = |key: &str| -> Result<Option<Vec<u8>>, StoreError> {
            Ok(t.get(key).map_err(db)?.map(|v| v.value().to_vec()))
        };
        Ok(at("indexed_upto")? != at(LANDED_UPTO_KEY)?)
    }

    /// The acknowledged end of the log, or None if this index has never applied a write.
    pub fn acknowledged(&self) -> Result<Option<Location>, StoreError> {
        acknowledged_in(&self.view()?)
    }

    pub fn indexed_upto(&self) -> Result<Location, StoreError> {
        Ok(self.acknowledged()?.unwrap_or(Location {
            segment: 0,
            offset: 0,
        }))
    }
}

impl crate::Store {
    /// Test hook: overwrites the landed entry of `change` with raw bytes (a damaged entry when
    /// `raw` is not a hash).
    #[doc(hidden)]
    pub fn set_landed_raw_for_tests(
        &mut self,
        change: &Hash,
        raw: &[u8],
    ) -> Result<(), StoreError> {
        self.index().set_landed_raw_for_tests(change, raw)
    }
}

/// The bytes a diagram row counts toward the cache's bound: its key, its value and 64.
fn diagram_row_bytes(key: &[u8], value: &[u8]) -> u64 {
    (key.len() as u64)
        .saturating_add(value.len() as u64)
        .saturating_add(64)
}

/// The diagram cache's `meta` count: None when the key is missing or not 8 bytes long.
fn diagram_count(
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<Option<u64>, StoreError> {
    Ok(meta
        .get(DIAGRAM_COUNT_KEY)
        .map_err(db)?
        .and_then(|v| <[u8; 8]>::try_from(v.value()).ok())
        .map(u64::from_le_bytes))
}

/// A count or depth value of the capacity tables: 8 bytes little-endian.
fn u64_from(v: &[u8]) -> Result<u64, StoreError> {
    <[u8; 8]>::try_from(v)
        .map(u64::from_le_bytes)
        .map_err(|_| StoreError::Db("a capacity count is not 8 bytes".into()))
}

/// [`Index`]'s query of the same name, in the read transaction `r`.
fn snapshot_delta_in(
    r: &impl ReadTables,
    landing: &Hash,
) -> Result<Option<(Hash, Location)>, StoreError> {
    let t = r.table(SNAPSHOT_DELTAS).map_err(db)?;
    match t.get(&landing.0[..]).map_err(db)? {
        Some(v) => Ok(Some(hash_at_from(v.value(), "snapshot delta entry")?)),
        None => Ok(None),
    }
}

/// [`Index`]'s query of the same name, in the read transaction `r`.
fn plan_seal_in(
    r: &impl ReadTables,
    landing: &Hash,
) -> Result<Option<(Hash, Location)>, StoreError> {
    let t = r.table(PLAN_SEALS).map_err(db)?;
    match t.get(&landing.0[..]).map_err(db)? {
        Some(v) => Ok(Some(hash_at_from(v.value(), "plan seal entry")?)),
        None => Ok(None),
    }
}

/// [`Index`]'s query of the same name, in the read transaction `r`.
fn signatures_before_in(
    r: &impl ReadTables,
    subject: &Hash,
    cap: usize,
    end: Location,
) -> Result<Vec<Hash>, StoreError> {
    let t = r.table(SIGNATURES).map_err(db)?;
    let typed = r.table(TYPED).map_err(db)?;
    let mut out = vec![];
    for item in t.range(&subject.0[..]..).map_err(db)? {
        let (k, _) = item.map_err(db)?;
        let key = k.value();
        if !key.starts_with(&subject.0) {
            break;
        }
        let id = signature_from(key)?.1;
        let at = typed
            .get(&typed_key(crate::kinds::SIGNATURE, &id)[..])
            .map_err(db)?
            .ok_or(StoreError::NotFound(id))?;
        if dec(at.value())? >= end {
            continue;
        }
        if out.len() == cap {
            return Err(crate::signature::over_per_subject());
        }
        out.push(id);
    }
    Ok(out)
}

/// [`Index`]'s query of the same name, in the read transaction `r`.
fn redaction_carrier_in(r: &impl ReadTables, carrier: &Hash) -> Result<Option<Hash>, StoreError> {
    let t = r.table(REDACTION_CARRIERS).map_err(db)?;
    match t.get(&carrier.0[..]).map_err(db)? {
        Some(v) => Ok(Some(hash_from(v.value(), "redaction carrier entry")?)),
        None => Ok(None),
    }
}

/// [`Index`]'s query of the same name, in the read transaction `r`.
fn for_each_carried_place_in(
    r: &impl ReadTables,
    before: Location,
    mut f: impl FnMut(Location, Hash) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    let t = r.table(REDACTION_CARRIED_AT).map_err(db)?;
    for item in t.range(..&loc_key(&before)[..]).map_err(db)? {
        let (k, v) = item.map_err(db)?;
        let loc = loc_from(k.value(), "carried place entry")?;
        f(loc, hash_from(v.value(), "carried place entry")?)?;
    }
    Ok(())
}

/// [`Index`]'s query of the same name, in the read transaction `r`.
fn redaction_span_row_at_in(
    r: &impl ReadTables,
    loc: &Location,
) -> Result<Option<SpanRow>, StoreError> {
    let t = r.table(REDACTION_SPANS).map_err(db)?;
    match t.get(&loc_key(loc)[..]).map_err(db)? {
        Some(v) => Ok(Some(span_row_from(*loc, v.value())?)),
        None => Ok(None),
    }
}

/// [`Index`]'s query of the same name, in the read transaction `r`.
fn redaction_requests_naming_in(
    r: &impl ReadTables,
    kind: u8,
    h: &Hash,
) -> Result<Vec<Hash>, StoreError> {
    let t = r.table(REDACTION_OBJECTS).map_err(db)?;
    let prefix = typed_key(kind, h);
    let mut out = vec![];
    for item in t.range(&prefix[..]..).map_err(db)? {
        let (k, _) = item.map_err(db)?;
        let key = k.value();
        if !key.starts_with(&prefix) {
            break;
        }
        out.push(hash_from(&key[33..], "redaction object entry")?);
    }
    Ok(out)
}

/// [`Index`]'s query of the same name, in the read transaction `r`.
fn redaction_applied_in(
    r: &impl ReadTables,
    request: &Hash,
) -> Result<Option<(Hash, Location)>, StoreError> {
    let t = r.table(REDACTION_APPLIED).map_err(db)?;
    match t.get(&request.0[..]).map_err(db)? {
        Some(v) => {
            let v = v.value();
            if v.len() != 44 {
                return Err(StoreError::Decode(format!(
                    "redaction apply entry is {} bytes",
                    v.len()
                )));
            }
            Ok(Some((
                hash_from(&v[..32], "redaction apply entry")?,
                loc_from(&v[32..], "redaction apply entry")?,
            )))
        }
        None => Ok(None),
    }
}

/// [`Index`]'s query of the same name, in the read transaction `r`.
fn get_ref_in(r: &impl ReadTables, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
    let t = r.table(REFS).map_err(db)?;
    Ok(t.get(name).map_err(db)?.map(|v| v.value().to_vec()))
}

/// [`Index`]'s query of the same name, in the read transaction `r`.
/// The refusal of a read under a move overlay prepared at `base` once the live index is at
/// `live`: an internal invariant, never a store format error.
pub(crate) fn stale_overlay(base: Location, live: Location) -> StoreError {
    StoreError::Db(format!(
        "a move overlay prepared over the index at {base:?} does not sit on the index at {live:?}"
    ))
}

fn acknowledged_in(r: &impl ReadTables) -> Result<Option<Location>, StoreError> {
    let t = r.table(META).map_err(db)?;
    t.get("indexed_upto")
        .map_err(db)?
        .map(|v| dec(v.value()))
        .transpose()
}

/// One read transaction of the index that a closure walk owns from its first query to its
/// return ([`Index::read_for_closure`]): every typed location, typed-kind pass, ref, seal,
/// delta, signature and removal row of the walk reads the index as it stood when it began. Each
/// query is the [`Index`] query of the same name, with the same key parsing and row checks.
pub(crate) struct IndexRead {
    txn: IndexView,
    /// Whether the active mask may hold a row, as [`Index::any_redaction_active`] read it once
    /// the transaction began.
    redacted: bool,
}

impl IndexRead {
    pub(crate) fn typed(&self, kind: u8, h: &Hash) -> Result<Option<Location>, StoreError> {
        typed_in(&self.txn, kind, h)
    }

    /// [`Index::producers`] in this transaction.
    pub(crate) fn producers(&self, version: &Hash) -> Result<Vec<Hash>, StoreError> {
        producers_in(&self.txn, version)
    }

    /// [`Index::landing_of`] in this transaction: the oldest landing of current canon's chain,
    /// as this transaction reads canon, that carries `change` or a replay of it.
    pub(crate) fn landing_of(&self, change: &Hash) -> Result<Option<Hash>, StoreError> {
        landing_of_in(&self.txn, change)
    }

    /// Whether the active mask may hold a row ([`Index::any_redaction_active`] as the
    /// transaction began): false means no frame this transaction reads is masked.
    pub(crate) fn may_mask(&self) -> bool {
        self.redacted
    }

    pub(crate) fn for_each_object_of(
        &self,
        kind: u8,
        f: impl FnMut(Hash) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        for_each_object_of_in(&self.txn, kind, f)
    }

    pub(crate) fn indexed_upto(&self) -> Result<Location, StoreError> {
        Ok(acknowledged_in(&self.txn)?.unwrap_or(Location {
            segment: 0,
            offset: 0,
        }))
    }

    pub(crate) fn get_ref(&self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        get_ref_in(&self.txn, name)
    }

    pub(crate) fn plan_seal(&self, landing: &Hash) -> Result<Option<(Hash, Location)>, StoreError> {
        plan_seal_in(&self.txn, landing)
    }

    pub(crate) fn snapshot_delta(
        &self,
        landing: &Hash,
    ) -> Result<Option<(Hash, Location)>, StoreError> {
        snapshot_delta_in(&self.txn, landing)
    }

    pub(crate) fn signatures_before(
        &self,
        subject: &Hash,
        cap: usize,
        end: Location,
    ) -> Result<Vec<Hash>, StoreError> {
        signatures_before_in(&self.txn, subject, cap, end)
    }

    pub(crate) fn redaction_span_row_at(
        &self,
        loc: &Location,
    ) -> Result<Option<SpanRow>, StoreError> {
        redaction_span_row_at_in(&self.txn, loc)
    }

    /// [`Index::redaction_span_at`] in this transaction.
    pub(crate) fn redaction_span_at(
        &self,
        loc: &Location,
    ) -> Result<Option<ActiveSpan>, StoreError> {
        if !self.redacted {
            return Ok(None);
        }
        Ok(self
            .redaction_span_row_at(loc)?
            .filter(SpanRow::masks)
            .map(|r| r.active))
    }

    pub(crate) fn redaction_applied(
        &self,
        request: &Hash,
    ) -> Result<Option<(Hash, Location)>, StoreError> {
        redaction_applied_in(&self.txn, request)
    }

    pub(crate) fn redaction_carrier(&self, carrier: &Hash) -> Result<Option<Hash>, StoreError> {
        redaction_carrier_in(&self.txn, carrier)
    }

    pub(crate) fn redaction_requests_naming(
        &self,
        kind: u8,
        h: &Hash,
    ) -> Result<Vec<Hash>, StoreError> {
        redaction_requests_naming_in(&self.txn, kind, h)
    }

    /// Calls `f` with the place and hash of every carried record frame that starts before
    /// `before`, in physical order: one range read of the carried-place rows, no log walk.
    pub(crate) fn for_each_carried_place(
        &self,
        before: Location,
        f: impl FnMut(Location, Hash) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        for_each_carried_place_in(&self.txn, before, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A hang guard only: no event within it fails the test. No timing decides a result.
    const HANG: Duration = Duration::from_secs(120);
    /// What the test sampler returns in place of redb's statistics.
    const SENTINEL: usize = 0x5e47_1ae1;

    /// What the test sees, in the order it happens.
    #[derive(Debug, PartialEq)]
    enum Seen {
        Gate(GateEvent),
        /// The test sampler ran; whether a writer held a dirty, uncommitted transaction then.
        Sampled {
            writer_active: bool,
        },
        /// The test sampler is in, holding the gate, and waits to be let go.
        SamplerIn,
    }

    /// A writer of the shared index under test, run on its own thread.
    type Writer = Box<dyn FnOnce() + Send>;

    /// The index under test, a handle each thread can take, and the writer it runs.
    struct Case {
        name: &'static str,
        index: Arc<dyn Fn() -> Arc<Index> + Send + Sync>,
        write: Arc<dyn Fn() -> Writer + Send + Sync>,
        _dirs: Vec<tempfile::TempDir>,
        _store: Option<crate::Store>,
    }

    /// `apply` on an index of its own.
    fn apply_case() -> Case {
        let dir = tempfile::tempdir().unwrap();
        let index = Arc::new(Index::open(&dir.path().join("index.redb")).unwrap());
        let n = Arc::new(AtomicU64::new(0));
        let handle = Arc::clone(&index);
        let writer = Arc::clone(&index);
        Case {
            name: "apply",
            index: Arc::new(move || Arc::clone(&handle)),
            write: Arc::new(move || {
                let (index, n) = (Arc::clone(&writer), Arc::clone(&n));
                Box::new(move || {
                    let i = n.fetch_add(1, Ordering::SeqCst);
                    let loc = Location {
                        segment: 0,
                        offset: 64 * (i + 1),
                    };
                    let entry = IndexEntry::Object {
                        kind: kinds::BLOCK,
                        hash: Hash::of(format!("gate {i}").as_bytes()),
                        loc,
                    };
                    index.apply(&[entry], loc).unwrap();
                })
            }),
            _dirs: vec![dir],
            _store: None,
        }
    }

    /// A reader's `DiagramCache::put`, as a render thread puts a drawing, on a store's index.
    fn diagram_case() -> Case {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::create(&dir.path().join("s")).unwrap();
        let reader = store.reader();
        let index = Arc::new(Index {
            core: Arc::clone(&reader.index().core),
            overlay: None,
        });
        let n = Arc::new(AtomicU64::new(0));
        Case {
            name: "diagram put",
            index: Arc::new(move || Arc::clone(&index)),
            write: Arc::new(move || {
                let (cache, n) = (reader.diagram_cache(), Arc::clone(&n));
                Box::new(move || {
                    let i = n.fetch_add(1, Ordering::SeqCst);
                    let mut key = Hash::of(b"gate source").0.to_vec();
                    key.extend(format!("/{i}").bytes());
                    cache.put(&key, &crate::CachedDrawing::File(format!("<svg>{i}</svg>")));
                })
            }),
            _dirs: vec![dir],
            _store: Some(store),
        }
    }

    /// Sends what the gate tells, sets the writer-active marker while a written transaction is
    /// uncommitted, and, with `hold`, holds each writer at its commit until `release` gives.
    fn probe(
        tx: mpsc::Sender<Seen>,
        active: Arc<AtomicBool>,
        hold: Option<mpsc::Receiver<()>>,
    ) -> Probe {
        let hold = Mutex::new(hold);
        Arc::new(move |e| {
            match e {
                GateEvent::Dirty => active.store(true, Ordering::SeqCst),
                GateEvent::Committed => active.store(false, Ordering::SeqCst),
                GateEvent::Contended => {}
            }
            let _ = tx.send(Seen::Gate(e));
            if e == GateEvent::Dirty
                && let Some(release) = &*hold.lock().unwrap()
            {
                release
                    .recv_timeout(HANG)
                    .expect("the test lets the writer go");
            }
        })
    }

    fn next(rx: &mpsc::Receiver<Seen>, case: &str) -> Seen {
        rx.recv_timeout(HANG)
            .unwrap_or_else(|e| panic!("{case}: no gate event: {e}"))
    }

    /// r700f: a sample of the index cache's statistics never meets a write transaction part
    /// way, for `apply` and for a reader's diagram put. A writer holds a written, uncommitted
    /// transaction; a sample admitted then would read redb's counters between a write hit and
    /// its total. The sample waits (the gate says `Contended`) and runs once the commit has
    /// ended, returning exactly what its sampler gave. The converse holds too: with the sampler
    /// in, a writer waits before it begins. The gate events are the oracle, never a timeout.
    #[test]
    fn r700f_cache_sample_excludes_index_writes() {
        for case in [apply_case(), diagram_case()] {
            let name = case.name;
            let index = (case.index)();
            // a write before the probe: the index holds pages, so the samples below are real
            (case.write)()();
            // writer first: the sample waits for the commit
            let active = Arc::new(AtomicBool::new(false));
            let (tx, rx) = mpsc::channel();
            let (release, held) = mpsc::channel();
            index.set_gate_probe_for_tests(Some(probe(
                tx.clone(),
                Arc::clone(&active),
                Some(held),
            )));
            let writer = std::thread::spawn((case.write)());
            assert_eq!(next(&rx, name), Seen::Gate(GateEvent::Dirty), "{name}");
            let sampler = {
                let (index, active, tx) = ((case.index)(), Arc::clone(&active), tx.clone());
                std::thread::spawn(move || {
                    index.sample_cache(|_| {
                        let writer_active = active.load(Ordering::SeqCst);
                        let _ = tx.send(Seen::Sampled { writer_active });
                        SENTINEL
                    })
                })
            };
            assert_eq!(
                next(&rx, name),
                Seen::Gate(GateEvent::Contended),
                "{name}: the sample ran while the writer held a dirty transaction"
            );
            release.send(()).unwrap();
            assert_eq!(next(&rx, name), Seen::Gate(GateEvent::Committed), "{name}");
            assert_eq!(
                next(&rx, name),
                Seen::Sampled {
                    writer_active: false
                },
                "{name}"
            );
            assert_eq!(sampler.join().unwrap(), SENTINEL, "{name}");
            writer.join().unwrap();
            // sampler first: the writer waits before it begins
            let (tx, rx) = mpsc::channel();
            index.set_gate_probe_for_tests(Some(probe(tx.clone(), Arc::clone(&active), None)));
            let (let_go, wait) = mpsc::channel::<()>();
            let sampler = {
                let (index, active, tx) = ((case.index)(), Arc::clone(&active), tx.clone());
                std::thread::spawn(move || {
                    index.sample_cache(|_| {
                        let writer_active = active.load(Ordering::SeqCst);
                        let _ = tx.send(Seen::SamplerIn);
                        wait.recv_timeout(HANG)
                            .expect("the test lets the sampler go");
                        let _ = tx.send(Seen::Sampled { writer_active });
                        SENTINEL
                    })
                })
            };
            assert_eq!(next(&rx, name), Seen::SamplerIn, "{name}");
            let writer = std::thread::spawn((case.write)());
            assert_eq!(
                next(&rx, name),
                Seen::Gate(GateEvent::Contended),
                "{name}: the writer began while the sample ran"
            );
            let_go.send(()).unwrap();
            assert_eq!(
                next(&rx, name),
                Seen::Sampled {
                    writer_active: false
                },
                "{name}"
            );
            assert_eq!(next(&rx, name), Seen::Gate(GateEvent::Dirty), "{name}");
            assert_eq!(next(&rx, name), Seen::Gate(GateEvent::Committed), "{name}");
            assert_eq!(sampler.join().unwrap(), SENTINEL, "{name}");
            writer.join().unwrap();
            index.set_gate_probe_for_tests(None);
            // a transaction dropped without its commit lets the gate go
            drop(index.begin_write().unwrap());
            assert!(
                index.core.metrics.try_lock().is_ok(),
                "{name}: a dropped write keeps the gate"
            );
            // with the writers stopped, the real sampler reads the real cache
            let bytes = index.cache_bytes();
            assert!(bytes > 0, "{name}: the writes' pages are cached");
            assert_eq!(bytes, index.core.db.cache_stats().used_bytes(), "{name}");
        }
        // the store's report: the map cache and the index cache, exactly
        let case = diagram_case();
        let reader = case._store.as_ref().unwrap().reader();
        (case.write)()();
        let index = reader.index_cache_bytes();
        assert!(index > 0);
        assert_eq!(
            reader.capped_cache_bytes(),
            reader.map_cache_bytes() + index
        );
    }

    /// r700f: every write transaction of a shared index begins through [`Index::begin_write`],
    /// which takes the gate, and the cache's statistics are read only through
    /// [`Index::sample_cache`]. The one other begin is the initialization's, before the index
    /// is shared.
    #[test]
    fn r700f_every_index_write_takes_the_cache_gate() {
        let src = include_str!("index.rs");
        let end = src.rfind(concat!("#[cfg(test)]\n", "mod tests {")).unwrap();
        let src = &src[..end];
        let begins: Vec<&str> = src
            .match_indices(concat!(".begin", "_write()"))
            .map(|(at, _)| {
                let start = src[..at]
                    .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
                    .map_or(0, |i| i + 1);
                &src[start..at]
            })
            .collect();
        let helper = begins.iter().filter(|b| **b == "self.core.db").count();
        let init = begins.iter().filter(|b| **b == "database").count();
        let through = begins.iter().filter(|b| **b == "self").count();
        assert_eq!((helper, init), (1, 1), "{begins:?}");
        assert_eq!(helper + init + through, begins.len(), "{begins:?}");
        assert!(through >= 16, "{begins:?}");
        assert_eq!(src.matches(concat!(".cache", "_stats()")).count(), 1);
    }
}
