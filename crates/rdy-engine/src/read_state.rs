//! Published read states (snap1): what a reader holds is an immutable `ReadState`, built lazily
//! and shared. The writer publishes a new one after every write, before the write returns, and
//! seeds the cells it can fill in O(ops) (the written view after a commit, canon after a landing).
use crate::check::rules::CompiledRules;
use crate::coverage::{CoverageMemo, Structural};
use crate::error::*;
use crate::lexicon::Lexicon;
use crate::paths::TreeNode;
use crate::semantic::state::SemanticState;
use crate::suggest::MentionScan;
use crate::tensions::Detector;
use crate::tensions::index::CanonIndex;
use crate::tensions::set::TensionCell;
use crate::vectors::{VectorWeights, WeightScope};
use crate::version::VposCache;
use crate::{AS_OF_CACHE_ENTRIES, Materialized, Scope};
use rdy_graph::Graph;
use rdy_model::{
    AltSet, AltStatus, Block, BlockId, Change, Hash, Intent, IntentStatus, Op, Proposal, Tag,
};
use rdy_schema::{AreaMatcher, Pack};
use rdy_store::format::StoreFeatures;
use rdy_store::holder::StoreMode;
use rdy_store::segment::Location;
use rdy_store::{Conflict, Merged, StoreReader, ViewHead};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) mod memo;

/// What a write changed, so that `Rdy::publish` re-reads only that and carries the rest over.
#[derive(Clone, Debug)]
pub enum Delta {
    /// Re-read everything; every cell starts empty.
    Full,
    /// `ops` were committed to `view` as the change `change`.
    Commit {
        view: String,
        change: Hash,
        ops: Vec<Op>,
    },
    /// `view`'s proposal landed as `landing`, applying `ops` to canon; the same batch rebased
    /// the views in `rebased` (the proposing view included) and closed the views in `closed`
    /// (the other members of the alternative set the landing chose, altg1).
    Landed {
        landing: Hash,
        view: String,
        ops: Vec<Op>,
        rebased: Vec<String>,
        closed: Vec<String>,
    },
    /// View `view` was created, forked, or had view ops appended (its head and set re-read).
    View { view: String },
    /// Coordination objects (intents, alternative sets) were written, and the same batch closed
    /// the views in `closed` (each one's head and set re-read, as `View` does).
    Coord { closed: Vec<String> },
    /// A tag was written.
    Tags,
    /// Each `(vkey, review)` of `reviews`: review `review` dismissed the tensions of vkey `vkey`,
    /// in one batch. Every cell is carried, and the tension set too (a dismissal is state on a
    /// still-computed tension, FW-CH7).
    Dismissed { reviews: Vec<(Hash, Hash)> },
    /// Review `review` set the mention of `entity` in `block` to dismissed (`dismissed`) or back
    /// to open: every cell is carried, as `Dismissed` carries them (no view content changed).
    MentionReviewed {
        block: BlockId,
        entity: BlockId,
        review: Hash,
        dismissed: bool,
    },
    /// A verdict, or an acceptance's semantic tension versions, was written for pair keys `keys`; `blocks` are their pairs' blocks, sorted and distinct. Every cell is carried; the semantic state re-reads those pairs; the tension set re-detects around the blocks (plan M2e1).
    Verdict {
        keys: Vec<Hash>,
        blocks: Vec<BlockId>,
    },
    /// Only the log moved (a proposal): no view content changed.
    Seq,
}

/// One scope's built state: its materialization, the merge's conflicts, and the derived
/// structures filled by whoever needs them first.
pub(crate) struct Built {
    pub(crate) m: Arc<Materialized>,
    pub(crate) conflicts: Arc<Vec<Conflict>>,
    pub(crate) graph: OnceLock<Arc<Graph>>,
    /// The full tree, memoised (filled by the tree reads).
    pub(crate) tree: OnceLock<Arc<Vec<TreeNode>>>,
    /// The entity lexicon (FW-EN1), memoised; carried across a write like the graph.
    pub(crate) lexicon: OnceLock<Arc<Lexicon>>,
    /// The vector weights of this state's lexicon (D-ZX5S6), made on first read; each idf and
    /// norm in them is computed when a read first asks for it. Never carried: a write drops only
    /// this state's lazy values, and a held state keeps its own.
    pub(crate) weights: OnceLock<Arc<VectorWeights>>,
    /// The structural layer of coverage (FW-CH1), memoised; carried across a write with the
    /// graph and the lexicon (`coverage::carry`, cc11).
    pub(crate) structural: OnceLock<Arc<Structural>>,
    /// Fix round 2: when `structural` was carried, the layer it was carried from and the blocks
    /// whose entries the carry recomputed (what a carry of the coverage issues reads).
    pub(crate) structural_from: OnceLock<(Arc<Structural>, Arc<BTreeSet<BlockId>>)>,
    /// The mention scans briefings made (FW-EN3), most recent first; carried across a write.
    pub(crate) mentions: Mutex<Vec<MentionScan>>,
    /// Canon's tension index (names, texts, supersedes), memoised; never carried.
    pub(crate) tension_index: OnceLock<Arc<CanonIndex>>,
    /// The canon part of the tension set for the state's detectors (FW-CH6), memoised; never
    /// carried.
    pub(crate) tension_canon: OnceLock<Result<Arc<crate::tensions::set::CanonPart>, RdyError>>,
    /// Canon's store state (each block's version at canon's head), memoised for the gate's
    /// merges onto canon (a proposal and its landing read it on one canon); never carried.
    pub(crate) snapshot: OnceLock<Arc<rdy_model::StateSnapshot>>,
    /// The deletes of a canon built in memory ([`ReadState::candidate_state_over`]); unset for
    /// every stored landing's state, whose deletes read as of it.
    pub(crate) deletes: OnceLock<Arc<crate::landing_check::ChainDeletes>>,
}

impl Built {
    pub(crate) fn new(m: Arc<Materialized>, conflicts: Arc<Vec<Conflict>>) -> Built {
        Built {
            m,
            conflicts,
            graph: OnceLock::new(),
            tree: OnceLock::new(),
            lexicon: OnceLock::new(),
            weights: OnceLock::new(),
            structural: OnceLock::new(),
            structural_from: OnceLock::new(),
            mentions: Mutex::new(vec![]),
            tension_index: OnceLock::new(),
            tension_canon: OnceLock::new(),
            snapshot: OnceLock::new(),
            deletes: OnceLock::new(),
        }
    }

    /// gcar1: this state with `ops` applied: the same conflicts and, only if this state's graph is
    /// built, that graph carried across the ops (their blocks' old edges out, their new ones in),
    /// which equals a rebuild. The lexicon is carried the same way when it is built (lex1), and
    /// so are the mention scans (`MentionScan::carried`). cc11: when the graph, the lexicon and
    /// the structural layer of coverage are all built, that layer is carried too
    /// (`coverage::carry`, under `pack`), unless the ops change entries its dirty set does not
    /// reach; then the next read rebuilds it. The tree, the tension index and canon part, and the
    /// vector weights are not carried: the next state computes its weights lazily from its own
    /// lexicon, so nothing here normalizes the corpus.
    pub(crate) fn after(&self, ops: &[Op], pack: &Pack) -> Built {
        self.after_seeded(ops, pack, None)
    }

    /// [`Built::after`], taking the candidate and its graph from `seed` when the seed was built
    /// on this state (its `from` is this state's blocks, and its `graph_from` this state's built
    /// graph) from the same `ops`, so the same ops are not applied twice. The result equals `after`'s: the seed is
    /// `from` with the same ops applied, and its graph is `graph_from` carried across them.
    pub(crate) fn after_seeded(&self, ops: &[Op], pack: &Pack, seed: Option<&CommitSeed>) -> Built {
        let seed = seed.filter(|s| Arc::ptr_eq(&s.from, &self.m) && s.ops == ops);
        let m = match seed {
            Some(s) => Arc::clone(&s.m),
            None => Arc::new(self.m.with(ops)),
        };
        let next = Built::new(Arc::clone(&m), Arc::clone(&self.conflicts));
        {
            let scans = self.mentions.lock().unwrap_or_else(|e| e.into_inner());
            if !scans.is_empty() {
                *next.mentions.lock().unwrap_or_else(|e| e.into_inner()) =
                    MentionScan::carried(&scans, &self.m, ops);
            }
        }
        let (graph, lexicon) = (self.graph.get(), self.lexicon.get());
        if graph.is_none() && lexicon.is_none() {
            return next;
        }
        let ids: BTreeSet<&BlockId> = ops.iter().map(Op::block_id).collect();
        let old = || ids.iter().filter_map(|id| self.m.get(id));
        let new = || ids.iter().filter_map(|id| m.get(id));
        if let Some(g) = graph {
            let carried = match seed {
                Some(s) if Arc::ptr_eq(&s.graph_from, g) => Arc::clone(&s.graph),
                _ => Arc::new(g.with_changes(old(), new())),
            };
            let _ = next.graph.set(carried);
        }
        if let Some(l) = lexicon {
            let _ = next.lexicon.set(Arc::new(l.with_changes(old(), new())));
        }
        if let Some((s, dirty)) = self.carried_structural(&next, ops, pack)
            && let Some(from) = self.structural.get()
        {
            let _ = next.structural.set(Arc::new(s));
            let _ = next
                .structural_from
                .set((Arc::clone(from), Arc::new(dirty)));
        }
        next
    }

    /// cc11: this state's structural layer carried across `ops` to `next` (this state with
    /// `ops` applied, its graph and lexicon carried), with the blocks it recomputed: `None` when
    /// this state's layer or graph, `next`'s graph or `next`'s lexicon is not built, or the carry gives
    /// up (`coverage::carry`). The call `after` makes, and the one the perf hook
    /// `coverage::carry_for_perf` times.
    pub(crate) fn carried_structural(
        &self,
        next: &Built,
        ops: &[Op],
        pack: &Pack,
    ) -> Option<(Structural, BTreeSet<BlockId>)> {
        let (prev, old_g, g, lex) = (
            self.structural.get()?,
            self.graph.get()?,
            next.graph.get()?,
            next.lexicon.get()?,
        );
        crate::coverage::carry(prev, &self.m, &next.m, old_g, g, lex, pack, ops)
    }
}

/// nb9: what a write's receipt of its created blocks built before the write was appended
/// (`brief::created_record_seeded`): `m`, the blocks `from` with the write's ops applied, and
/// `graph`, the graph `graph_from` (the graph of `from`) carried across those ops. The publish
/// of that write seeds the view's next build with them ([`Built::after_seeded`]) instead of
/// applying the ops to the same build again; only for the same build, graph and `ops`.
pub(crate) struct CommitSeed {
    pub(crate) ops: Vec<Op>,
    pub(crate) from: Arc<Materialized>,
    pub(crate) graph_from: Arc<Graph>,
    pub(crate) m: Arc<Materialized>,
    pub(crate) graph: Arc<Graph>,
}

/// What one scope reads, captured when the state was published, and its build cell.
pub(crate) struct Entry {
    /// The view's name; None for canon and as-of entries.
    pub(crate) name: Option<String>,
    /// The landing the entry's changes apply to (None: the empty state).
    pub(crate) base: Option<Hash>,
    pub(crate) head: Option<ViewHead>,
    pub(crate) included: Arc<Vec<Hash>>,
    pub(crate) cell: OnceLock<Result<Arc<Built>, RdyError>>,
    /// How many blocks the entry's merge records a conflict on, when counted without a build
    /// (`ReadState::view_list`); an entry carried over by a publish keeps it.
    pub(crate) conflict_count: OnceLock<usize>,
    /// The block ids the included changes write, memoised (`ReadState::view_touched`).
    pub(crate) touched: OnceLock<Arc<BTreeSet<BlockId>>>,
    /// The view is a landing being checked ([`ReadState::candidate_state_over`]).
    pub(crate) of_landing: bool,
}

impl Entry {
    /// An unbuilt entry.
    pub(crate) fn new(
        name: Option<String>,
        base: Option<Hash>,
        head: Option<ViewHead>,
        included: Arc<Vec<Hash>>,
    ) -> Entry {
        Entry {
            name,
            base,
            head,
            included,
            cell: OnceLock::new(),
            conflict_count: OnceLock::new(),
            touched: OnceLock::new(),
            of_landing: false,
        }
    }

    /// The build, if one finished without an error.
    pub(crate) fn built_ok(&self) -> Option<&Arc<Built>> {
        self.cell.get().and_then(|r| r.as_ref().ok())
    }

    /// Pre-sets the build (a seed the writer computed in O(ops)).
    pub(crate) fn seed(&mut self, built: Built) {
        self.seed_shared(Arc::new(built));
    }

    /// Pre-sets the build to one another entry holds (same base, same set).
    pub(crate) fn seed_shared(&mut self, built: Arc<Built>) {
        self.cell = OnceLock::from(Ok(built));
    }

    /// Whether this view entry floats on canon: a view (with a head) that is unpinned and
    /// includes nothing reads as canon, whatever its stored base.
    pub(crate) fn floats(&self) -> bool {
        self.head.as_ref().is_some_and(|h| !h.pinned) && self.included.is_empty()
    }
}

/// insc1: the changes the in-flight state merges onto canon: the distinct changes of every open
/// view that includes any (from a pinned view, those not yet landed), sorted by hash, and for
/// each the open views whose set holds it, by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InflightSet {
    pub changes: Vec<Hash>,
    pub views_of: BTreeMap<Hash, Vec<String>>,
}

/// An intent whose latest version is open (withdrawn ones are left out; an expired one stays,
/// since expiry is read-time): that version, decoded, and when the intent was first posted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenIntent {
    pub version: Hash,
    pub intent: Intent,
    /// The first version's `at_ms`.
    pub posted_at_ms: i64,
}

/// The coordination refs as a state was published: each intent's and each alternative set's
/// stable id mapped to its latest version, and indexes of the open intents and of the open and
/// the settled sets, so that a write reads its view's set and the intents on what it wrote, a
/// briefing the intents on what it covers, and the gate a member view's settled set, without
/// reading every intent or set ever made.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoordHeads {
    pub intents: BTreeMap<Hash, Hash>,
    pub alt_sets: BTreeMap<Hash, Hash>,
    /// Each intent whose latest version is open, by stable id. Readers filter expiry by `now`.
    pub open_intents: BTreeMap<Hash, OpenIntent>,
    /// Each open alternative set: stable id to its latest version and that version.
    pub open_alts: BTreeMap<Hash, (Hash, AltSet)>,
    /// Each member view of an open set, mapped to that set's stable id.
    pub alt_members: BTreeMap<String, Hash>,
    /// Each chosen or abandoned set: stable id to its latest version and that version.
    pub settled_alts: BTreeMap<Hash, (Hash, AltSet)>,
    /// Each member view of a settled set's latest version that the set did not choose (every
    /// member of an abandoned set, every other member of a chosen one), mapped to those sets'
    /// stable ids. A version of such a view that chose nothing can no longer land (altg1).
    pub lost_members: BTreeMap<String, Vec<Hash>>,
    /// Each open or chosen set's bindings, by stable id (msw20). An abandoned set has no entry.
    pub alt_binds: BTreeMap<Hash, Arc<AltBinds>>,
}

/// The bindings of one alternative set (msw20, FW-AL1): what each change is bound to, fixed when
/// it entered the set, and for a chosen set, the choice.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AltBinds {
    /// Each bound change, mapped to the member view it is bound to.
    pub bound: BTreeMap<Hash, String>,
    /// The choice, when the set is chosen.
    pub chosen: Option<AltChosenBy>,
}

/// The member a chosen set chose, the landing that chose it, and the decisions that landing's
/// changes created (sorted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AltChosenBy {
    pub member: String,
    pub landing: Hash,
    pub decisions: Vec<BlockId>,
}

impl CoordHeads {
    /// The heads `intents` and `alt_sets` as the store holds them now, with the open-intent and
    /// the open-set indexes. An intent or a set whose latest version equals its version in `prev`
    /// keeps `prev`'s entry (a version is a content hash, so its status and fields are the same);
    /// only a new or moved one is read. A publish therefore reads the intents and sets it
    /// changed, not every one ever made.
    pub(crate) fn read(
        reader: &StoreReader,
        prev: &CoordHeads,
        intents: BTreeMap<Hash, Hash>,
        alt_sets: BTreeMap<Hash, Hash>,
    ) -> Result<CoordHeads, RdyError> {
        let mut open_intents = BTreeMap::new();
        for (stable, version) in &intents {
            if prev.intents.get(stable) == Some(version) {
                if let Some(entry) = prev.open_intents.get(stable) {
                    open_intents.insert(*stable, entry.clone());
                }
                continue;
            }
            let intent = reader.intent(version)?;
            if intent.status != IntentStatus::Open {
                continue;
            }
            // the first post's time: the version itself, the moved entry's, or the first version
            let posted_at_ms = if stable == version {
                intent.at_ms
            } else if let Some(entry) = prev.open_intents.get(stable) {
                entry.posted_at_ms
            } else {
                reader.intent(stable)?.at_ms
            };
            open_intents.insert(
                *stable,
                OpenIntent {
                    version: *version,
                    intent,
                    posted_at_ms,
                },
            );
        }
        let mut open_alts = BTreeMap::new();
        let mut settled_alts = BTreeMap::new();
        for (stable, version) in &alt_sets {
            if prev.alt_sets.get(stable) == Some(version) {
                if let Some(entry) = prev.open_alts.get(stable) {
                    open_alts.insert(*stable, entry.clone());
                } else if let Some(entry) = prev.settled_alts.get(stable) {
                    settled_alts.insert(*stable, entry.clone());
                }
                continue;
            }
            let set = reader.alt_set(version)?;
            if set.status == AltStatus::Open {
                open_alts.insert(*stable, (*version, set));
            } else {
                settled_alts.insert(*stable, (*version, set));
            }
        }
        let mut alt_members = BTreeMap::new();
        for (stable, (_, set)) in &open_alts {
            for m in &set.members {
                // a view is in at most one open set; were it in two, the first by id wins
                alt_members.entry(m.view.clone()).or_insert(*stable);
            }
        }
        // msw20: each open and each chosen set's bindings; history does not change, so a set
        // whose latest version is unchanged keeps `prev`'s entry
        let mut alt_binds = BTreeMap::new();
        for (stable, (version, set)) in open_alts.iter().chain(&settled_alts) {
            if prev.alt_sets.get(stable) == Some(version)
                && let Some(entry) = prev.alt_binds.get(stable)
            {
                alt_binds.insert(*stable, Arc::clone(entry));
                continue;
            }
            if let Some(b) = crate::alt::alt_binds(reader, version, set)? {
                alt_binds.insert(*stable, Arc::new(b));
            }
        }
        let mut lost_members: BTreeMap<String, Vec<Hash>> = BTreeMap::new();
        for (stable, (_, set)) in &settled_alts {
            let chosen = match &set.status {
                AltStatus::Chosen { member, .. } => Some(member.as_str()),
                _ => None,
            };
            for m in set
                .members
                .iter()
                .filter(|m| Some(m.view.as_str()) != chosen)
            {
                lost_members
                    .entry(m.view.clone())
                    .or_default()
                    .push(*stable);
            }
        }
        Ok(CoordHeads {
            intents,
            alt_sets,
            open_intents,
            open_alts,
            alt_members,
            settled_alts,
            lost_members,
            alt_binds,
        })
    }
}

/// For each block an in-flight change writes, the last such change in the merge's order.
pub(crate) type LastWriters = imbl::HashMap<BlockId, Hash>;

thread_local! {
    static INFLIGHT_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Test hook: this thread's count of in-flight builds that merged in-flight changes (not
/// carried by a commit). A test reads the difference over a call.
#[doc(hidden)]
pub fn inflight_builds() -> u64 {
    INFLIGHT_BUILDS.with(std::cell::Cell::get)
}

/// The in-flight scope's cell: its set, then the entry built from it (named `inflight`, on
/// canon's head), both computed on first read unless a publish carried them over. `last` is
/// filled with the build (or carried with it): a commit carries the build only when its change
/// merges after the last writer of every block it writes (see `Rdy::inflight_after_commit`).
#[derive(Default)]
pub(crate) struct InflightCell {
    pub(crate) set: OnceLock<Result<Arc<InflightSet>, RdyError>>,
    pub(crate) entry: OnceLock<Result<Arc<Entry>, RdyError>>,
    pub(crate) last: OnceLock<Arc<LastWriters>>,
}

impl InflightCell {
    /// A cell whose set is known and whose entry is still to build.
    pub(crate) fn with_set(set: Arc<InflightSet>) -> InflightCell {
        InflightCell {
            set: OnceLock::from(Ok(set)),
            entry: OnceLock::new(),
            last: OnceLock::new(),
        }
    }

    /// The set, if it was computed without an error.
    pub(crate) fn set_ok(&self) -> Option<&Arc<InflightSet>> {
        self.set.get().and_then(|r| r.as_ref().ok())
    }

    /// The entry's build, if one finished without an error.
    pub(crate) fn built_ok(&self) -> Option<&Arc<Built>> {
        self.entry
            .get()
            .and_then(|r| r.as_ref().ok())
            .and_then(|e| e.built_ok())
    }
}

/// The in-flight entry for `set` on canon's head `canon_head`, unbuilt.
pub(crate) fn inflight_entry(canon_head: Option<Hash>, set: &InflightSet) -> Entry {
    Entry::new(
        Some(crate::session::INFLIGHT_SCOPE.to_string()),
        canon_head,
        None,
        Arc::new(set.changes.clone()),
    )
}

/// The in-flight set of `views` (insc1): every open view with a non-empty set contributes its
/// changes, a pinned view only those no landing carried yet.
pub(crate) fn inflight_set_of(
    reader: &StoreReader,
    views: &imbl::HashMap<String, Arc<Entry>>,
) -> Result<InflightSet, RdyError> {
    let mut views_of: BTreeMap<Hash, Vec<String>> = BTreeMap::new();
    for (name, entry) in views {
        let Some(head) = entry.head.as_ref() else {
            continue;
        };
        if head.closed || entry.included.is_empty() {
            continue;
        }
        for c in entry.included.iter() {
            if head.pinned && reader.landing_of(c)?.is_some() {
                continue;
            }
            views_of.entry(*c).or_default().push(name.clone());
        }
    }
    for names in views_of.values_mut() {
        names.sort();
        names.dedup();
    }
    Ok(InflightSet {
        changes: views_of.keys().copied().collect(),
        views_of,
    })
}

/// Whether `ops`, in order, apply cleanly to `m`: each create names a block absent there, and
/// each update or delete names as its base the block's version there (after the earlier ops).
pub(crate) fn applies_cleanly(m: &Materialized, ops: &[Op]) -> bool {
    let mut now: HashMap<&BlockId, Option<Hash>> = HashMap::new();
    for op in ops {
        let id = op.block_id();
        let current = match now.get(id) {
            Some(v) => *v,
            None => m.version_of(id),
        };
        if current != op.base() {
            return false;
        }
        let next = match op {
            Op::Create { block } | Op::Update { block, .. } => Some(block.version_hash()),
            Op::Delete { .. } => None,
        };
        now.insert(id, next);
    }
    true
}

/// One least-recently-used list of entries by hash, least recently used at the front.
type EntryLru = Mutex<VecDeque<(Hash, Arc<Entry>)>>;

/// The as-of entries, shared by `Rdy` and every state it publishes: at most
/// `AS_OF_CACHE_ENTRIES`, least recently used at the front. ls8: the proposal versions' entries
/// beside them, by version hash, at most as many; a version never changes, so neither list is
/// ever stale.
#[derive(Default)]
pub(crate) struct AsOfCache {
    pub(crate) lru: EntryLru,
    pub(crate) proposals: EntryLru,
    /// QA only: the entries the lists dropped that something still holds.
    #[cfg(feature = "qa-memory-census")]
    evicted: Mutex<Vec<std::sync::Weak<Entry>>>,
    /// QA only: how often the lists were cleared.
    #[cfg(feature = "qa-memory-census")]
    clears: std::sync::atomic::AtomicU64,
}

fn lock_lru(lru: &EntryLru) -> std::sync::MutexGuard<'_, VecDeque<(Hash, Arc<Entry>)>> {
    lru.lock().unwrap_or_else(|e| e.into_inner())
}

/// Adds `entry` for `h` at the most recently used end of `lru` and drops the least recently used
/// beyond the cap.
fn push_capped(lru: &mut VecDeque<(Hash, Arc<Entry>)>, h: Hash, entry: &Arc<Entry>) {
    lru.push_back((h, Arc::clone(entry)));
    while lru.len() > AS_OF_CACHE_ENTRIES {
        lru.pop_front();
    }
}

impl AsOfCache {
    /// How many entries both lists hold.
    pub(crate) fn held(&self) -> usize {
        lock_lru(&self.lru).len() + lock_lru(&self.proposals).len()
    }

    /// Tests only (`ReadState::release_cache_for_tests`): empties both lists.
    pub(crate) fn release(&self) {
        *lock_lru(&self.lru) = VecDeque::new();
        *lock_lru(&self.proposals) = VecDeque::new();
        #[cfg(feature = "qa-memory-census")]
        {
            *self.evicted.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<(Hash, Arc<Entry>)>> {
        lock_lru(&self.lru)
    }

    /// Drops every entry (entries built under an old pack must not serve a new one).
    pub(crate) fn clear(&self) {
        #[cfg(feature = "qa-memory-census")]
        self.clears
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.lock().clear();
        lock_lru(&self.proposals).clear();
    }

    /// The entry for landing `h`, marked most recently used; a new one evicts the least recently
    /// used beyond the cap. `h` must be a landing. The index read that checks it runs outside the
    /// lock, so readers of other landings never wait on it.
    fn touch(&self, reader: &StoreReader, h: &Hash) -> Result<Arc<Entry>, RdyError> {
        if let Some(entry) = Self::hit(&mut self.lock(), h) {
            return Ok(entry);
        }
        if !reader.has_kind(rdy_store::kinds::LANDING, h)? {
            return Err(RdyError::new(
                E_NOT_FOUND,
                format!("{} is not a landing", h.short()),
                "read as of a version (tag:<version>) or a landing in rdy log (landing:<id>)",
            ));
        }
        let mut lru = self.lock();
        // another reader may have added it while the lock was free
        if let Some(entry) = Self::hit(&mut lru, h) {
            return Ok(entry);
        }
        let entry = Arc::new(Entry::new(None, Some(*h), None, Arc::new(vec![])));
        #[cfg(feature = "qa-memory-census")]
        self.census_evicting(&lru);
        push_capped(&mut lru, *h, &entry);
        Ok(entry)
    }

    /// ls8: the entry for proposal version `v`, marked most recently used: no name, the version's
    /// base, no head and its changes in their stored order, so it reads as a view with that base
    /// and that set reads, conflicts included. The store read runs outside the lock.
    fn touch_proposal(&self, reader: &StoreReader, v: &Hash) -> Result<Arc<Entry>, RdyError> {
        if let Some(entry) = Self::hit(&mut lock_lru(&self.proposals), v) {
            return Ok(entry);
        }
        let p = proposal_version_in(reader, v)?;
        let mut lru = lock_lru(&self.proposals);
        if let Some(entry) = Self::hit(&mut lru, v) {
            return Ok(entry);
        }
        let entry = Arc::new(Entry::new(None, p.canon_at, None, Arc::new(p.changes)));
        #[cfg(feature = "qa-memory-census")]
        self.census_evicting(&lru);
        push_capped(&mut lru, *v, &entry);
        Ok(entry)
    }

    /// The cached entry for `h`, moved to the most recently used end.
    fn hit(lru: &mut VecDeque<(Hash, Arc<Entry>)>, h: &Hash) -> Option<Arc<Entry>> {
        let at = lru.iter().position(|(x, _)| x == h)?;
        let hit = lru.remove(at).expect("found above");
        let entry = Arc::clone(&hit.1);
        lru.push_back(hit);
        Some(entry)
    }

    /// The entry for `h` if cached, without marking it used.
    fn peek(&self, h: &Hash) -> Option<Arc<Entry>> {
        Self::peek_in(&self.lru, h)
    }

    /// ls8: the entry for proposal version `v` if cached, without marking it used.
    fn peek_proposal(&self, v: &Hash) -> Option<Arc<Entry>> {
        Self::peek_in(&self.proposals, v)
    }

    fn peek_in(lru: &EntryLru, h: &Hash) -> Option<Arc<Entry>> {
        lock_lru(lru)
            .iter()
            .find(|(x, _)| x == h)
            .map(|(_, e)| Arc::clone(e))
    }

    /// Drops `entry` (a failed build) so that a later read retries it: an as-of or proposal
    /// entry outlives every publish, so its cell must not keep an error.
    fn forget(&self, entry: &Arc<Entry>) {
        self.lock().retain(|(_, e)| !Arc::ptr_eq(e, entry));
        lock_lru(&self.proposals).retain(|(_, e)| !Arc::ptr_eq(e, entry));
    }
}

/// ls8: proposal version `v` as stored; `E_NOT_FOUND` when `v` is not a proposal version.
pub(crate) fn proposal_version_in(reader: &StoreReader, v: &Hash) -> Result<Proposal, RdyError> {
    if !reader.has_kind(rdy_store::kinds::PROPOSAL, v)? {
        return Err(RdyError::new(
            E_NOT_FOUND,
            format!("{} is not a proposal version", v.short()),
            "read a proposal version with proposal:P-<id>@<n>",
        ));
    }
    Ok(reader.proposal(v)?)
}

/// The log end of `store` and the features of its sealed log, for a state's `seq` and
/// `features`. A seal can add a feature, so a publish reads both again after it seals.
pub(crate) fn log_end_features(store: &rdy_store::Store) -> (Location, Arc<StoreFeatures>) {
    (store.log_end(), Arc::new(store.features().clone()))
}

/// Whether `store` may hold a check record now: its `check_request` feature, the open held
/// batch's included. Read where a state is published, with `seq`.
pub(crate) fn check_records(store: &rdy_store::Store) -> bool {
    store.has_feature_now(rdy_store::format::FEATURE_CHECK_REQUEST)
}

/// The compiled rules a state judges with ([`ReadState::compiled_rules`]).
#[derive(Clone)]
pub(crate) enum StateRules {
    /// The loaded pack's, compiled when it was loaded and shared by every state published under
    /// it.
    Loaded(Arc<CompiledRules>),
    /// An explicit candidate's, under a pack its caller gives that is not the loaded one:
    /// compiled from that pack, in memory, on first use. No project file is read.
    Given(Arc<OnceLock<Result<Arc<CompiledRules>, RdyError>>>),
}

/// An immutable published state of the project: the heads, view sets and tags it was published
/// with, and lazily built materializations. A held state never follows a later write.
pub struct ReadState {
    pub(crate) seq: Location,
    /// The store features of the log up to `seq`, set together with it ([`log_end_features`]). A
    /// dump's header takes them from here: the live index may already name a later feature.
    pub(crate) features: Arc<StoreFeatures>,
    /// Whether the store had the `check_request` feature when this state was published: false
    /// means the log holds no CHECK_REQUEST, Check REVIEW or AcceptVerdict ANSWER up to `seq`
    /// (each activates it in the batch that first writes one), so the check verdict reads skip
    /// their walks ([`check_records`]).
    pub(crate) check_records: bool,
    pub(crate) canon_head: Option<Hash>,
    pub(crate) canon: Arc<Entry>,
    /// Exactly the views with a `view/` ref.
    pub(crate) views: imbl::HashMap<String, Arc<Entry>>,
    pub(crate) tags: Arc<Vec<(semver::Version, Tag)>>,
    pub(crate) pack: Arc<Pack>,
    /// The pack's areas, compiled once (arn1).
    pub(crate) areas: Arc<AreaMatcher>,
    /// The pack's rules, compiled once per loaded pack, with that pack's verdict cache.
    pub(crate) rules: StateRules,
    /// The project directory.
    pub(crate) root: Arc<std::path::Path>,
    /// Whether reads may look at files under `root` or the user's config (a linked checkout's
    /// HEAD). False only for an explicit candidate's state ([`ReadState::candidate_state`]),
    /// whose every input is a record or the caller's.
    pub(crate) reads_files: bool,
    /// Whether `canon_head` is the caller's explicit base rather than the store's canon. True
    /// only for an explicit candidate's state ([`ReadState::candidate_state`]): its base, even
    /// none (a first landing's `prev`), is an input of the check, so a holder's refusal of canon
    /// reads does not apply to it. A pushed view's state at an op
    /// ([`ReadState::pushed_view_state`]) is one: its base is the view's base at that op. Every
    /// other state, published or held, keeps that refusal.
    pub(crate) explicit_base: bool,
    /// The site's name and description, parsed from `.rdy.yaml` by a full publish.
    pub(crate) name: Arc<str>,
    pub(crate) description: Option<Arc<str>>,
    /// `reviews.require_up_to_date` in `.rdy.yaml`, read by a full publish (FW-HB1).
    pub(crate) require_up_to_date: bool,
    /// `views.idle_days` in `.rdy.yaml` (default 14), read by a full publish.
    pub(crate) idle_days: u32,
    /// `coverage.target` in `.rdy.yaml` (default 80), read by a full publish.
    pub(crate) coverage_target: u32,
    /// `coverage.gate` in `.rdy.yaml` (default `off`), read by a full publish (D-ZWP7Q).
    pub(crate) coverage_gate: crate::CoverageGate,
    /// `propose.cadence` (default `break`), read by a full publish (FW-PC1).
    pub(crate) propose_cadence: crate::ProposeCadence,
    /// `propose.changes` (default 10), read by a full publish (FW-PC1).
    pub(crate) propose_changes: u32,
    /// `decisions.home` in `.rdy.yaml`, read by a full publish (FW-PR2).
    pub(crate) decisions_home: Option<Arc<str>>,
    /// `site.base_path` in `.rdy.yaml` (default `/`), read by a full publish (D-94BT2). It is
    /// configuration, not source content or a stored record.
    pub(crate) site_base_path: String,
    pub(crate) reader: StoreReader,
    pub(crate) as_of: Arc<AsOfCache>,
    /// The version-position cache, shared like `as_of` (read by the state's version reads).
    pub(crate) vpos: Arc<Mutex<VposCache>>,
    /// The blocks each open proposal version writes, shared like `vpos` (read by `inflight`).
    pub(crate) proposal_touched: crate::inflight::ProposalTouched,
    /// Canon's version steps, kept across canon builds and shared like `vpos` (restatement
    /// drift's canon form, final review I2).
    pub(crate) canon_step_cache: Arc<crate::history::StepCache>,
    /// insc1: the in-flight scope's set and build.
    pub(crate) inflight_cell: Arc<InflightCell>,
    /// The coordination refs as this state was published.
    pub(crate) coord_heads: Arc<CoordHeads>,
    /// What the foreign log delivered, beside canon and the views, as of this state's log end
    /// (repo links). Never part of a scope's materialization.
    pub(crate) foreign: Arc<crate::foreign::ForeignState>,
    /// The `plan/` refs as this state was published: each view's latest plan version. A
    /// structurally shared map: a plan write's publish replaces only its own views' entries.
    pub(crate) plan_heads: imbl::OrdMap<String, Hash>,
    /// Where the retirements that re-affirmation cards name began, as far as read (final review
    /// F4): shared by every state the publishes carry to; a full publish starts afresh.
    pub(crate) retirement_origins: Arc<crate::pending::reaffirm::RetirementOrigins>,
    /// cgr1: the coordination graph, built on first read; never carried to the next state.
    pub(crate) coord: OnceLock<Result<Arc<crate::coord_graph::CoordIndex>, RdyError>>,
    /// The event-derived tension set, built on first read; a publish that changes nothing it
    /// reads keeps it.
    pub(crate) tensions: Arc<TensionCell>,
    /// Each dismissed tension's vkey, mapped to the review that dismissed it.
    pub(crate) dismissals: Arc<imbl::OrdMap<Hash, Hash>>,
    /// Each (block, entity) pair whose latest mention review dismisses it, mapped to that review
    /// (FW-CV4).
    pub(crate) mention_dismissals: Arc<imbl::OrdMap<(BlockId, BlockId), Hash>>,
    /// The verdicts and semantic tensions (plan M2e1): re-read by a full publish, the written
    /// pairs re-read by a verdict, else carried.
    pub(crate) semantic: Arc<SemanticState>,
    /// `reviews.lease_ttl` in `.rdy.yaml`, in milliseconds, read by a full publish.
    pub(crate) lease_ttl_ms: i64,
    /// The coverage issues of the scopes read in this state (FW-CH1), memoised; never carried.
    pub(crate) coverage_memo: CoverageMemo,
    /// The gate's landing reads on this state ([`memo`]), memoised; never carried.
    pub(crate) memo: memo::ReadMemo,
    /// The history ref as this state was published, and its progress, read once on first use
    /// ([`crate::partial_history`]); never stored.
    pub(crate) history: Arc<crate::partial_history::HistoryCell>,
    /// The tension detectors: the registry, unless a test set others.
    pub(crate) detectors: &'static [&'static dyn Detector],
    /// A `Full` publish that failed to read the heads: every read of this state returns it.
    pub(crate) error: Option<RdyError>,
}

/// How many open views a missing-block search looks at.
pub const MISSING_BLOCK_VIEWS: usize = 32;
/// The most distinct CHANGE frames one missing-block search reads.
pub const MISSING_BLOCK_FRAMES: usize = 4_096;
/// The most ops one missing-block search examines.
pub const MISSING_BLOCK_OPS: usize = 100_000;
/// The most payload bytes one missing-block search reads.
pub const MISSING_BLOCK_BYTES: u64 = 67_108_864;
/// The sentence a search over the first [`MISSING_BLOCK_VIEWS`] open views adds when more views
/// exist.
const VIEWS_CAPPED: &str =
    " Only the first 32 open views were checked; list views with rdy_view before retrying.";
/// The sentence a search that reached a frame, op or byte bound adds.
const SEARCH_CAPPED: &str =
    " The open-view hint reached its search limit; list views with rdy_view before retrying.";

/// The bounds of one missing-block search. Production uses [`SearchLimits::DEFAULT`]; a test
/// hook takes smaller ones, so a bound is proved without a store of that size.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchLimits {
    pub views: usize,
    pub frames: usize,
    pub ops: usize,
    pub bytes: u64,
}

impl SearchLimits {
    /// The bounds of the hint.
    pub const DEFAULT: SearchLimits = SearchLimits {
        views: MISSING_BLOCK_VIEWS,
        frames: MISSING_BLOCK_FRAMES,
        ops: MISSING_BLOCK_OPS,
        bytes: MISSING_BLOCK_BYTES,
    };
}

/// How a missing-block search ended.
enum Search {
    /// The first open view whose changes write the block.
    Found(String),
    /// No view among those checked writes it; `more_views`: open views beyond the first 32 exist.
    Clear { more_views: bool },
    /// A frame, op or byte bound ended the search.
    Capped,
}

impl ReadState {
    /// The store's log end when this state was published.
    pub fn seq(&self) -> Location {
        self.seq
    }

    pub fn canon_head(&self) -> Option<Hash> {
        self.canon_head
    }

    pub fn pack(&self) -> &Pack {
        &self.pack
    }

    /// The pack's rules, compiled: the handle the loaded pack was compiled into, the same for
    /// every state published under it. An explicit candidate under another pack compiles that
    /// pack's rules once, on first use; its refusal is the pack's `E_CONFIG`.
    pub fn compiled_rules(&self) -> Result<Arc<CompiledRules>, RdyError> {
        match &self.rules {
            StateRules::Loaded(rules) => Ok(Arc::clone(rules)),
            StateRules::Given(cell) => cell
                .get_or_init(|| crate::check::rules::compile_pack_rules(&self.pack))
                .clone(),
        }
    }

    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    pub fn reader(&self) -> &StoreReader {
        &self.reader
    }

    /// The state that `reader` holds, read as a full publish reads a state (D-ZNZZK "The
    /// reads"): its log end, canon, views, tags, coordination, plan, foreign and review heads,
    /// read from `reader`, with new caches and no cell built. The pack, the project directory
    /// and the gate settings are this state's. It is never published. With a reader under a
    /// move overlay ([`StoreReader::with_overlay`]) it is the state the holder will publish once
    /// the move is applied, and nothing is written.
    pub fn over(&self, reader: StoreReader) -> Result<ReadState, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let seq = reader.indexed_upto()?;
        let features = reader.store_features()?;
        let canon_head = reader.canon_head()?;
        let coord_heads = Arc::new(CoordHeads::read(
            &reader,
            &CoordHeads::default(),
            reader.intent_heads()?.into_iter().collect(),
            reader.alt_heads()?.into_iter().collect(),
        )?);
        let foreign = Arc::new(if features.has(rdy_store::format::FEATURE_FOREIGN_COPY) {
            crate::foreign::ForeignState::read(&reader, seq, None)?
        } else {
            crate::foreign::ForeignState::empty(seq)
        });
        let plan_heads = crate::plan::api::plan_heads_in(&reader)?;
        let semantic = Arc::new(SemanticState::read(&reader)?);
        let dismissals = Arc::new(reader.dismissals()?.into_iter().collect());
        // only the pairs whose latest review dismisses
        let mut mention_dismissals = imbl::OrdMap::new();
        for (block, entity, review) in reader.mention_reviews()? {
            if reader.review(&review)?.verdict == rdy_model::Verdict::Dismiss {
                mention_dismissals.insert((block, entity), review);
            }
        }
        let mut views = imbl::HashMap::new();
        for (name, _) in reader.refs_with_prefix("view/")? {
            let name = name.strip_prefix("view/").unwrap_or(&name).to_string();
            let Some(head) = reader.view_head(&name)? else {
                continue;
            };
            let included = reader.included_at(&name, &head)?;
            let entry = Entry::new(Some(name.clone()), head.base, Some(head), included);
            views.insert(name, Arc::new(entry));
        }
        // the version tags, in version order (as a full publish reads them)
        let mut tags: Vec<(semver::Version, Tag)> = reader
            .refs_with_prefix("tag/")?
            .into_iter()
            .filter_map(|(_, value)| {
                let bytes = <[u8; 32]>::try_from(value.as_slice()).ok()?;
                let t = reader.read_tag(&Hash(bytes)).ok()?;
                crate::version::parse_version(&t.name).ok().map(|v| (v, t))
            })
            .collect();
        tags.sort_by(|a, b| a.0.cmp_precedence(&b.0));
        let caches = crate::handle::EpochCaches::new();
        Ok(ReadState {
            seq,
            check_records: features.has(rdy_store::format::FEATURE_CHECK_REQUEST),
            features: Arc::new(features),
            canon_head,
            canon: Arc::new(Entry::new(None, canon_head, None, Arc::new(vec![]))),
            views,
            tags: Arc::new(tags),
            pack: Arc::clone(&self.pack),
            areas: Arc::clone(&self.areas),
            rules: self.rules.clone(),
            root: Arc::clone(&self.root),
            reads_files: self.reads_files,
            explicit_base: self.explicit_base,
            name: Arc::clone(&self.name),
            description: self.description.clone(),
            require_up_to_date: self.require_up_to_date,
            idle_days: self.idle_days,
            coverage_target: self.coverage_target,
            coverage_gate: self.coverage_gate,
            propose_cadence: self.propose_cadence,
            propose_changes: self.propose_changes,
            decisions_home: self.decisions_home.clone(),
            site_base_path: self.site_base_path.clone(),
            history: Arc::new(crate::partial_history::HistoryCell::capture(&reader)),
            reader,
            as_of: caches.as_of,
            vpos: caches.vpos,
            proposal_touched: caches.proposal_touched,
            canon_step_cache: caches.canon_step_cache,
            inflight_cell: Arc::default(),
            coord_heads,
            foreign,
            plan_heads,
            retirement_origins: Arc::default(),
            coord: OnceLock::new(),
            tensions: Arc::default(),
            dismissals,
            mention_dismissals: Arc::new(mention_dismissals),
            semantic,
            lease_ttl_ms: self.lease_ttl_ms,
            coverage_memo: Default::default(),
            memo: Default::default(),
            detectors: self.detectors,
            error: None,
        })
    }

    /// The views with a `view/` ref, sorted.
    ///
    /// On a state that holds an error (every content read returns it) this answers from the
    /// state before the failed publish, as `has_view`, `view_head` and `included` do: a caller
    /// that reads only these four sees the earlier views and no error.
    pub fn view_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.views.keys().cloned().collect();
        names.sort();
        names
    }

    /// Whether `name` has a `view/` ref; on a state that holds an error, as of the state before
    /// the failed publish (see `view_names`).
    pub fn has_view(&self, name: &str) -> bool {
        self.views.contains_key(name)
    }

    /// View `name`'s head; on a state that holds an error, as of the state before the failed
    /// publish (see `view_names`).
    pub fn view_head(&self, name: &str) -> Option<&ViewHead> {
        self.views.get(name).and_then(|e| e.head.as_ref())
    }

    /// The changes view `name` includes (empty for a view with no ref); on a state that holds an
    /// error, as of the state before the failed publish (see `view_names`).
    pub fn included(&self, name: &str) -> Arc<Vec<Hash>> {
        self.views
            .get(name)
            .map(|e| Arc::clone(&e.included))
            .unwrap_or_default()
    }

    /// Whether the project requires a proposal's base to be canon's head when it lands
    /// (`reviews.require_up_to_date`), as the config read when this state was published.
    pub fn require_up_to_date(&self) -> bool {
        self.require_up_to_date
    }

    /// Days without a write after which an open view is idle (`views.idle_days`), as the config
    /// read when this state was published.
    pub fn idle_days(&self) -> u32 {
        self.idle_days
    }

    /// The coverage, in percent, at which onboarding is done (`coverage.target`), as the config
    /// read when this state was published.
    pub fn coverage_target(&self) -> u32 {
        self.coverage_target
    }

    /// What the coverage gate does (`coverage.gate`), as the config read when this state was
    /// published.
    pub fn coverage_gate(&self) -> crate::CoverageGate {
        self.coverage_gate
    }

    /// The gate settings a readiness read takes and the assessment's config digest follows
    /// (O18): `reviews.require_up_to_date` and `coverage.gate`.
    pub fn gate_config(&self) -> crate::readiness::assessment::GateConfig {
        crate::readiness::assessment::GateConfig {
            require_up_to_date: self.require_up_to_date,
            coverage_gate: self.coverage_gate,
        }
    }

    /// When an agent proposes (`propose.cadence`), as the config read when this state was
    /// published.
    pub fn propose_cadence(&self) -> crate::ProposeCadence {
        self.propose_cadence
    }

    /// The changes that make a proposal due under cadence `changes` (`propose.changes`), as the
    /// config read when this state was published.
    pub fn propose_changes(&self) -> u32 {
        self.propose_changes
    }

    /// The verdicts and semantic tensions of this state (plan M2e1).
    pub fn semantic(&self) -> &Arc<SemanticState> {
        &self.semantic
    }

    /// How long a claimed review request stays leased (`reviews.lease_ttl`, minutes × 60 000; 0
    /// means no lease), as the config read when this state was published.
    pub fn lease_ttl_ms(&self) -> i64 {
        self.lease_ttl_ms
    }

    /// The doc a decision given no parent is recorded in (`decisions.home`: a path, key or id),
    /// as the config read when this state was published.
    pub fn decisions_home(&self) -> Option<&str> {
        self.decisions_home.as_deref()
    }

    /// The path every link and asset of the static site starts at (`site.base_path`): `/`, or an
    /// absolute path that ends with `/`. It is the config read when this state was published; the
    /// getter reads no file.
    pub fn site_base_path(&self) -> &str {
        &self.site_base_path
    }

    /// The landing view `name` reads on: canon's head for a view with no ref or one that floats
    /// (unpinned, nothing included), else the view's stored base.
    pub fn effective_base(&self, name: &str) -> Option<Hash> {
        match self.views.get(name) {
            Some(e) if !e.floats() => e.head.as_ref().and_then(|h| h.base),
            _ => self.canon_head,
        }
    }

    /// The conflict the scope's merge recorded on block `id`, if any.
    pub fn conflict_on(&self, scope: &Scope, id: &BlockId) -> Result<Option<Conflict>, RdyError> {
        Ok(self
            .conflicts(scope)?
            .iter()
            .find(|c| c.block == *id)
            .cloned())
    }

    pub fn materialized(&self, scope: &Scope) -> Result<Arc<Materialized>, RdyError> {
        Ok(Arc::clone(&self.built(scope)?.m))
    }

    /// The scope's graph, filled on first use. A scope other than canon carries canon's graph
    /// across the blocks that differ (`carried_from_canon`), so it shares canon's maps.
    pub fn graph(&self, scope: &Scope) -> Result<Arc<Graph>, RdyError> {
        let built = self.built(scope)?;
        if built.graph.get().is_none()
            && let Some(g) = self.carried_from_canon(
                &built,
                |c| self.graph_of(c),
                |g, o, n| g.with_changes(o, n),
            )
        {
            return Ok(Arc::clone(built.graph.get_or_init(|| g)));
        }
        Ok(self.graph_of(&built))
    }

    /// `built`'s graph, built from its blocks on first use.
    fn graph_of(&self, built: &Built) -> Arc<Graph> {
        Arc::clone(built.graph.get_or_init(|| {
            Arc::new(Graph::build_with(
                built.m.iter(),
                Arc::clone(self.reader.tracking()),
            ))
        }))
    }

    /// The scope's entity lexicon (FW-EN1), built with the scope and filled on first use. A scope
    /// other than canon carries canon's lexicon, as [`ReadState::graph`] does.
    pub fn lexicon(&self, scope: &Scope) -> Result<Arc<Lexicon>, RdyError> {
        let built = self.built(scope)?;
        if built.lexicon.get().is_none()
            && let Some(l) = self.carried_from_canon(
                &built,
                |c| self.lexicon_of(c),
                |l, o, n| l.with_changes(o, n),
            )
        {
            return Ok(Arc::clone(built.lexicon.get_or_init(|| l)));
        }
        Ok(self.lexicon_of(&built))
    }

    /// `built`'s lexicon, built from its blocks on first use.
    fn lexicon_of(&self, built: &Built) -> Arc<Lexicon> {
        Arc::clone(
            built
                .lexicon
                .get_or_init(|| Arc::new(Lexicon::build(&self.pack, built.m.iter()))),
        )
    }

    /// A structure of `built` (its graph or its lexicon) carried from canon's: canon's own
    /// (`of`) with the blocks that differ between the two swapped (`carry`), which equals a
    /// build from `built`'s blocks and shares canon's maps. `None` when `built` is canon's build,
    /// canon is not built, or more blocks differ than `built` holds (a build is then cheaper).
    fn carried_from_canon<T>(
        &self,
        built: &Arc<Built>,
        of: impl FnOnce(&Built) -> Arc<T>,
        carry: impl for<'a> FnOnce(&T, Vec<&'a Block>, Vec<&'a Block>) -> T,
    ) -> Option<Arc<T>> {
        let c = self.canon.built_ok()?;
        if Arc::ptr_eq(c, built) {
            return None;
        }
        if Arc::ptr_eq(&c.m, &built.m) {
            return Some(of(c));
        }
        let (old, new) = c.m.delta_to(&built.m);
        if old.len() + new.len() > built.m.len() {
            return None;
        }
        Some(Arc::new(carry(&of(c), old, new)))
    }

    /// The vector weights of `ws` (D-ZX5S6), nothing computed until a read asks. A read scope's
    /// weights are made once per build and kept on it, over the scope's lexicon: a floating view
    /// shares canon's, a write starts the next state's afresh, and a held state keeps its own.
    pub fn vector_weights(&self, ws: WeightScope<'_>) -> Result<Arc<VectorWeights>, RdyError> {
        match ws {
            WeightScope::Read(scope) => {
                let built = self.built(scope)?;
                if let Some(w) = built.weights.get() {
                    return Ok(Arc::clone(w));
                }
                let lexicon = self.lexicon(scope)?;
                Ok(Arc::clone(
                    built
                        .weights
                        .get_or_init(|| Arc::new(VectorWeights::of(lexicon))),
                ))
            }
        }
    }

    /// Whether `scope`'s lexicon is built in this state. Never builds, and never marks an as-of
    /// scope used.
    pub fn lexicon_built(&self, scope: &Scope) -> bool {
        self.peek_entry(scope)
            .as_deref()
            .and_then(Entry::built_ok)
            .is_some_and(|b| b.lexicon.get().is_some())
    }

    /// ls8: proposal version `v` as stored; `E_NOT_FOUND` when `v` is not a proposal version.
    pub fn proposal_version(&self, v: &Hash) -> Result<Proposal, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        proposal_version_in(&self.reader, v)
    }

    /// ls8: the landing proposal version `v` is based on (`None` before the first landing),
    /// read from its cached entry.
    pub fn proposal_base(&self, v: &Hash) -> Result<Option<Hash>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        Ok(self.as_of.touch_proposal(&self.reader, v)?.base)
    }

    /// The conflicts the scope's merge recorded (always empty for canon and as-of scopes).
    pub fn conflicts(&self, scope: &Scope) -> Result<Arc<Vec<Conflict>>, RdyError> {
        Ok(Arc::clone(&self.built(scope)?.conflicts))
    }

    pub fn block(&self, scope: &Scope, id: &BlockId) -> Result<Block, RdyError> {
        self.materialized(scope)?.get(id).cloned().ok_or_else(|| {
            RdyError::new(
                E_UNKNOWN_BLOCK,
                format!("no block {id}"),
                self.missing_block_fix(scope, id, "check the id with rdy_read"),
            )
        })
    }

    /// The block `id` of `scope` when the scope reads and holds it, else `None`: a probe, which
    /// gives no recovery hint and so searches no view ([`ReadState::block`] does).
    pub(crate) fn held_block(&self, scope: &Scope, id: &BlockId) -> Option<Block> {
        self.materialized(scope).ok()?.get(id).cloned()
    }

    /// The fix of a read of block `id` in `scope` that was otherwise sound and found no such
    /// block: `fallback`, or, when exactly the first open view (by name) that writes the block
    /// holds it, the scope to read it in. Only canon, in-flight and view scopes search: absence
    /// in a historical scope is history. The search reads this state's own captured views, never
    /// another project; it materializes at most one view, and a search that cannot finish within
    /// its bounds, or fails to read, keeps `fallback` (with a sentence when a bound ended it).
    pub fn missing_block_fix(&self, scope: &Scope, id: &BlockId, fallback: &str) -> String {
        self.missing_block_fix_within(scope, id, fallback, SearchLimits::DEFAULT)
    }

    /// [`ReadState::missing_block_fix`] under the bounds `limits` (a test hook).
    #[doc(hidden)]
    pub fn missing_block_fix_within(
        &self,
        scope: &Scope,
        id: &BlockId,
        fallback: &str,
        limits: SearchLimits,
    ) -> String {
        let own = match scope {
            Scope::Canon | Scope::Inflight => None,
            Scope::View(v) => Some(v.as_str()),
            Scope::At(_) | Scope::Proposal(_) => return fallback.to_string(),
        };
        if self.error.is_some() {
            return fallback.to_string();
        }
        match self.open_view_with(own, id, limits) {
            Ok(Search::Found(view)) => match self.materialized(&Scope::View(view.clone())) {
                Ok(m) if m.get(id).is_some() => {
                    format!("this id is in open view {view}; read with scope view:{view}")
                }
                _ => fallback.to_string(),
            },
            Ok(Search::Clear { more_views: true }) => format!("{fallback}{VIEWS_CAPPED}"),
            Ok(Search::Capped) => format!("{fallback}{SEARCH_CAPPED}"),
            Ok(Search::Clear { more_views: false }) | Err(_) => fallback.to_string(),
        }
    }

    /// The first open view by name (other than `own`), among the first
    /// [`MISSING_BLOCK_VIEWS`] open ones, whose included changes write block `id` as a create or an update;
    /// a view whose written ids are already memoised answers from them. A change is read through
    /// the indexed raw reader and the bounded decoder once per call, within
    /// [`MISSING_BLOCK_FRAMES`] frames, [`MISSING_BLOCK_OPS`] ops and [`MISSING_BLOCK_BYTES`]
    /// payload bytes in all; a frame's stored length is checked before it is read.
    fn open_view_with(
        &self,
        own: Option<&str>,
        id: &BlockId,
        limits: SearchLimits,
    ) -> Result<Search, RdyError> {
        let mut seen: HashMap<Hash, bool> = HashMap::new();
        let (mut ops, mut bytes) = (0usize, 0u64);
        let mut checked = 0usize;
        for name in self.view_names() {
            if own == Some(name.as_str()) {
                continue;
            }
            let (Some(entry), Some(head)) = (self.views.get(&name), self.view_head(&name)) else {
                continue;
            };
            if head.closed {
                continue;
            }
            if checked == limits.views {
                return Ok(Search::Clear { more_views: true });
            }
            checked += 1;
            if let Some(touched) = entry.touched.get() {
                if touched.contains(id) {
                    return Ok(Search::Found(name));
                }
                continue;
            }
            for change in entry.included.iter() {
                let writes = match seen.get(change) {
                    Some(w) => *w,
                    None => {
                        if seen.len() == limits.frames {
                            return Ok(Search::Capped);
                        }
                        let len = self.reader.stored_len(rdy_store::kinds::CHANGE, change)?;
                        if bytes.saturating_add(len) > limits.bytes {
                            return Ok(Search::Capped);
                        }
                        bytes += len;
                        let (raw, payload) =
                            self.reader.get_kind_raw(rdy_store::kinds::CHANGE, change)?;
                        let decoded: Change = rdy_store::codec::decode_bounded(raw, &payload)
                            .map_err(|_| {
                                RdyError::from(rdy_store::StoreError::Decode(format!(
                                    "change {change} does not decode"
                                )))
                            })?;
                        let mut writes = false;
                        for op in &decoded.ops {
                            if ops == limits.ops {
                                return Ok(Search::Capped);
                            }
                            ops += 1;
                            if matches!(op, Op::Create { block } | Op::Update { block, .. } if block.id == *id)
                            {
                                writes = true;
                                break;
                            }
                        }
                        seen.insert(*change, writes);
                        writes
                    }
                };
                if writes {
                    return Ok(Search::Found(name));
                }
            }
        }
        Ok(Search::Clear { more_views: false })
    }

    /// insc1: the changes the in-flight scope merges onto canon, and the open views holding each.
    pub fn inflight_set(&self) -> Result<Arc<InflightSet>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        self.inflight_cell
            .set
            .get_or_init(|| inflight_set_of(&self.reader, &self.views).map(Arc::new))
            .clone()
    }

    /// The coordination refs (intents and alternative sets, stable id to latest version) as
    /// this state was published.
    pub fn coord_heads(&self) -> &CoordHeads {
        &self.coord_heads
    }

    /// The latest plan version of `view` as this state was published (its `plan/<view>` ref).
    pub(crate) fn plan_head(&self, view: &str) -> Option<Hash> {
        self.plan_heads.get(view).copied()
    }

    /// The in-flight entry, made from the set on first use.
    fn inflight_entry(&self) -> Result<Arc<Entry>, RdyError> {
        self.inflight_cell
            .entry
            .get_or_init(|| {
                let set = self.inflight_set()?;
                Ok(Arc::new(inflight_entry(self.canon_head, &set)))
            })
            .clone()
    }

    /// Test hook: whether `scope`'s materialization and graph are built in this state. Never
    /// builds, and never marks an as-of scope used.
    #[doc(hidden)]
    pub fn is_built(&self, scope: &Scope) -> (bool, bool) {
        match self.peek_entry(scope).as_deref().and_then(Entry::built_ok) {
            Some(b) => (true, b.graph.get().is_some()),
            None => (false, false),
        }
    }

    /// The state an explicit candidate is judged on (D-0WWYR): canon at `base`, one view `view`
    /// that holds `changes` on that base, and the pack and gate settings of `inputs`. Every other
    /// input is a record this state's reader holds: the proposals, plans, answers, verdicts,
    /// tensions, coordination and foreign records. It reads no other view and no view's plan, no
    /// project file and no user config. Its caches are its own, so nothing built under another
    /// canon or pack serves it, and nothing it builds serves a published state. It is never
    /// published.
    pub(crate) fn candidate_state(
        &self,
        base: Option<Hash>,
        view: &str,
        changes: &[Hash],
        inputs: &crate::landing_check::CheckInputs,
    ) -> ReadState {
        // the loaded pack's compiled rules when the candidate is judged under that pack
        let rules = if inputs.pack == *self.pack {
            self.rules.clone()
        } else {
            StateRules::Given(Arc::default())
        };
        let pack = Arc::new(inputs.pack.clone());
        let head = ViewHead {
            head: candidate_head(base, view, changes),
            base,
            len: changes.len() as u64,
            owner: None,
            pinned: false,
            closed: false,
            last_write_ms: 0,
        };
        let mut views = imbl::HashMap::new();
        views.insert(
            view.to_string(),
            Arc::new(Entry::new(
                Some(view.to_string()),
                base,
                Some(head),
                Arc::new(changes.to_vec()),
            )),
        );
        let caches = crate::handle::EpochCaches::new();
        ReadState {
            seq: self.seq,
            features: Arc::clone(&self.features),
            check_records: self.check_records,
            canon_head: base,
            canon: Arc::new(Entry::new(None, base, None, Arc::new(vec![]))),
            views,
            tags: Arc::clone(&self.tags),
            areas: Arc::new(pack.area_matcher()),
            rules,
            reader: self.reader.with_tracking(pack.tracking()),
            pack,
            root: Arc::clone(&self.root),
            reads_files: false,
            explicit_base: true,
            name: Arc::clone(&self.name),
            description: self.description.clone(),
            require_up_to_date: inputs.require_up_to_date,
            idle_days: self.idle_days,
            coverage_target: inputs.coverage_target,
            coverage_gate: inputs.coverage_gate,
            propose_cadence: inputs.propose_cadence,
            propose_changes: inputs.propose_changes,
            decisions_home: inputs.decisions_home.as_deref().map(Arc::from),
            site_base_path: self.site_base_path.clone(),
            as_of: caches.as_of,
            vpos: caches.vpos,
            proposal_touched: caches.proposal_touched,
            canon_step_cache: caches.canon_step_cache,
            inflight_cell: Arc::default(),
            coord_heads: Arc::clone(&self.coord_heads),
            foreign: Arc::clone(&self.foreign),
            plan_heads: Default::default(),
            retirement_origins: Arc::default(),
            coord: OnceLock::new(),
            tensions: Arc::default(),
            dismissals: Arc::clone(&self.dismissals),
            mention_dismissals: Arc::clone(&self.mention_dismissals),
            semantic: Arc::clone(&self.semantic),
            lease_ttl_ms: self.lease_ttl_ms,
            coverage_memo: Default::default(),
            memo: Default::default(),
            history: Arc::clone(&self.history),
            detectors: self.detectors,
            error: self.error.clone(),
        }
    }

    /// [`ReadState::candidate_state`] on a `prev` state that may be built in memory (D-2QX9W
    /// Gate result): canon reads `prev.state`, not a stored landing's snapshot, and its head is
    /// `prev.at`, the last stored landing under it. The view merges `changes` onto `prev.state`,
    /// and deletions read as of `prev.at` (`merge_onto`'s `at`). Both builds are made here, so no
    /// scope build of this state reads canon's state from the store. With `prev` a stored
    /// landing's own state, it reads as `candidate_state` on that landing.
    pub(crate) fn candidate_state_over(
        &self,
        prev: &crate::landing_check::PrevState,
        view: &str,
        changes: &[Hash],
        inputs: &crate::landing_check::CheckInputs,
    ) -> Result<ReadState, RdyError> {
        let mut st = self.candidate_state(prev.at, view, changes, inputs);
        let snap = (*prev.state).clone();
        let canon = Built::new(
            Arc::new(materialize(&st.reader, None, snap)?),
            Arc::new(vec![]),
        );
        let _ = canon.snapshot.set(Arc::clone(&prev.state));
        if let Some(d) = &prev.deletes {
            let _ = canon.deletes.set(Arc::clone(d));
        }
        let canon = Arc::new(canon);
        let mut entry = Entry::new(None, prev.at, None, Arc::new(vec![]));
        entry.seed_shared(Arc::clone(&canon));
        st.canon = Arc::new(entry);
        if let Some(old) = st.views.get(view).cloned()
            && !old.floats()
        {
            let list = old
                .included
                .iter()
                .map(|c| st.reader.change(c))
                .collect::<Result<Vec<Change>, _>>()?;
            let merged = match &prev.deletes {
                Some(d) => {
                    let given = d.of_changes(&st, &prev.state, &list)?;
                    st.reader.merge_onto_given(&prev.state, &list, &given)?
                }
                None => st.reader.merge_onto(prev.at, &prev.state, &list)?,
            };
            let by_id: HashMap<Hash, Change> = old.included.iter().copied().zip(list).collect();
            let mut entry = Entry::new(
                old.name.clone(),
                old.base,
                old.head.clone(),
                Arc::clone(&old.included),
            );
            entry.of_landing = true;
            entry.seed(build_merged(
                &st.reader,
                Some(&canon),
                None,
                &entry,
                merged,
                &by_id,
            )?);
            st.views.insert(view.to_string(), Arc::new(entry));
        }
        Ok(st)
    }

    /// The state of a pushed view at one op of its chain (D-00ZG2): canon at `head.base`, and one
    /// view `name` with `head` and the changes its chain includes at `head.head`. It is
    /// [`ReadState::candidate_state`] with this state's pack and gate settings and the view's own
    /// head in place of a candidate's, so it reads with `Scope::View(name)` and is never
    /// published. A view at an op that includes nothing reads its base.
    pub fn pushed_view_state(&self, name: &str, head: ViewHead) -> Result<ReadState, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let included = self.reader.included_at(name, &head)?;
        let inputs = crate::landing_check::CheckInputs::of_state(self);
        let mut st = self.candidate_state(head.base, name, &included, &inputs);
        let base = head.base;
        st.views.insert(
            name.to_string(),
            Arc::new(Entry::new(
                Some(name.to_string()),
                base,
                Some(head),
                included,
            )),
        );
        Ok(st)
    }

    /// Whether reads may look at files: the project's config and the user's (a linked
    /// checkout's HEAD). False for an explicit candidate's state.
    pub(crate) fn reads_files(&self) -> bool {
        self.reads_files
    }

    /// A holder's refusal of every read that needs canon (`holder reads need a tag or
    /// landing`): a holder has no canon, so its scopes are tags and landings only. A state with a
    /// canon head is never a holder's, so only a state without one reads the store's mode. An
    /// explicit candidate's state reads the base its caller names, never the store's canon, so
    /// it is never refused (an empty base is a first landing's `prev`).
    pub(crate) fn refuse_holder_canon(&self) -> Result<(), RdyError> {
        if self.explicit_base {
            return Ok(());
        }
        if self.canon_head.is_none() && self.reader.mode()? == StoreMode::Holder {
            return Err(crate::holder::needs_tag());
        }
        Ok(())
    }

    /// The entry `scope` reads in this state, if there is one. Never builds, and never marks an
    /// as-of scope used. A floating view reads canon's entry, as `built` does; the in-flight
    /// scope reads its cell's entry when one was made without an error.
    fn peek_entry(&self, scope: &Scope) -> Option<Arc<Entry>> {
        match scope {
            Scope::Canon => Some(Arc::clone(&self.canon)),
            Scope::View(v) => match self.views.get(v) {
                Some(e) if e.floats() => Some(Arc::clone(&self.canon)),
                e => e.cloned(),
            },
            Scope::At(h) => self.as_of.peek(h),
            Scope::Proposal(v) => self.as_of.peek_proposal(v),
            Scope::Inflight => self
                .inflight_cell
                .entry
                .get()
                .and_then(|r| r.as_ref().ok())
                .cloned(),
        }
    }

    /// The one lookup behind every read of a scope: its entry's build, built on first use. A view
    /// with no ref, or one that floats (unpinned, nothing included), reads canon's entry; an
    /// as-of read marks its entry used in the shared cache.
    /// The store's state of canon's head, read once per canon build: what the gate merges a
    /// version's changes onto.
    pub(crate) fn canon_snapshot(&self) -> Result<Arc<rdy_model::StateSnapshot>, RdyError> {
        let built = self.built(&Scope::Canon)?;
        if let Some(s) = built.snapshot.get() {
            return Ok(Arc::clone(s));
        }
        let s = self.reader.state_of(self.canon_head)?;
        Ok(Arc::clone(built.snapshot.get_or_init(|| Arc::new(s))))
    }

    /// The store state of landing `base` as this state reads it: for an explicit candidate whose
    /// canon head is `base`, its canon's state, which may be built in memory
    /// ([`ReadState::candidate_state_over`]); else the stored landing's state.
    pub(crate) fn state_at(
        &self,
        base: Option<Hash>,
    ) -> Result<Arc<rdy_model::StateSnapshot>, RdyError> {
        if self.explicit_base && base == self.canon_head {
            return self.canon_snapshot();
        }
        Ok(Arc::new(self.reader.state_of(base)?))
    }

    /// The deletes of an explicit candidate's canon built in memory, if it has them.
    fn built_deletes(&self) -> Option<Arc<crate::landing_check::ChainDeletes>> {
        if !self.explicit_base {
            return None;
        }
        self.canon.built_ok()?.deletes.get().cloned()
    }

    /// The deletes a merge onto `state`, the state of landing `base`, reads for the blocks of
    /// `blocks` that `state` lacks: those of an explicit candidate's canon built in memory when
    /// `base` is its head ([`crate::landing_check::ChainDeletes`]), else `merge_deleters`'s as
    /// of `base`.
    pub(crate) fn merge_deleters<'a>(
        &self,
        base: Option<Hash>,
        state: &rdy_model::StateSnapshot,
        blocks: impl IntoIterator<Item = &'a BlockId>,
    ) -> Result<HashMap<BlockId, Hash>, RdyError> {
        match self.built_deletes() {
            Some(d) if base == self.canon_head => d.deleters(self, state, blocks),
            _ => Ok(self.reader.merge_deleters(base.as_ref(), state, blocks)?),
        }
    }

    /// `deleters_at` of one block as of landing `head`, as [`ReadState::merge_deleters`] reads
    /// it.
    pub(crate) fn deleter_at(
        &self,
        block: &BlockId,
        head: Option<Hash>,
    ) -> Result<Option<Hash>, RdyError> {
        match self.built_deletes() {
            Some(d) if head == self.canon_head => {
                let canon = self.canon_snapshot()?;
                Ok(d.deleters(self, &canon, [block])?.remove(block))
            }
            _ => Ok(self.reader.deleter_at(block, head.as_ref())?),
        }
    }

    /// `merge_checked` of `changes` onto canon's state, with the deletes this state reads
    /// ([`ReadState::merge_deleters`]). The outer error is a read of those deletes; the inner
    /// one is the merge's refusal.
    pub(crate) fn merge_checked_on_canon(
        &self,
        changes: &[Change],
    ) -> Result<Result<(Merged, Vec<usize>), rdy_store::StoreError>, RdyError> {
        let canon = self.canon_snapshot()?;
        Ok(match self.built_deletes() {
            Some(d) => {
                let given = d.of_changes(self, &canon, changes)?;
                self.reader.merge_checked_given(&canon, changes, &given)
            }
            None => self.reader.merge_checked(&canon, changes),
        })
    }

    pub(crate) fn built(&self, scope: &Scope) -> Result<Arc<Built>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        if !matches!(scope, Scope::At(_)) {
            self.refuse_holder_canon()?;
        }
        match scope {
            Scope::Canon => self.build(&self.canon),
            Scope::View(v) => match self.views.get(v) {
                Some(entry) if !entry.floats() => self.build(entry),
                _ => self.build(&self.canon),
            },
            Scope::At(h) => {
                let entry = self.as_of.touch(&self.reader, h)?;
                let built = self.build(&entry);
                if built.is_err() {
                    self.as_of.forget(&entry);
                }
                built
            }
            Scope::Proposal(v) => {
                let entry = self.as_of.touch_proposal(&self.reader, v)?;
                let built = self.build(&entry);
                if built.is_err() {
                    self.as_of.forget(&entry);
                }
                built
            }
            Scope::Inflight => {
                let entry = self.inflight_entry()?;
                entry
                    .cell
                    .get_or_init(|| self.build_inflight(&entry).map(Arc::new))
                    .clone()
            }
        }
    }

    fn build(&self, entry: &Entry) -> Result<Arc<Built>, RdyError> {
        entry
            .cell
            .get_or_init(|| {
                build_entry(
                    &self.reader,
                    &self.pack,
                    self.canon_for(entry).map(|b| &**b),
                    self.near_for(entry).map(|b| &**b),
                    entry,
                    None,
                )
                .map(Arc::new)
            })
            .clone()
    }

    /// The in-flight entry's build (`build_entry`'s), recording the last writer of each block
    /// in the merge's order in the cell. A merge of in-flight changes is counted by
    /// [`inflight_builds`].
    fn build_inflight(&self, entry: &Entry) -> Result<Built, RdyError> {
        let canon = self.canon_for(entry).map(|b| &**b);
        let near = self.near_for(entry).map(|b| &**b);
        if entry.included.is_empty() {
            let _ = self.inflight_cell.last.set(Arc::default());
            return build_entry(&self.reader, &self.pack, canon, near, entry, None);
        }
        INFLIGHT_BUILDS.with(|c| c.set(c.get() + 1));
        let list = entry
            .included
            .iter()
            .map(|c| self.reader.change(c))
            .collect::<Result<Vec<Change>, _>>()?;
        let merged =
            self.reader
                .merge_onto(entry.base, &self.reader.state_of(entry.base)?, &list)?;
        let by_id: HashMap<Hash, Change> = entry.included.iter().copied().zip(list).collect();
        let mut last = LastWriters::new();
        for id in &merged.order {
            if let Some(c) = by_id.get(id) {
                for op in &c.ops {
                    last.insert(op.block_id().clone(), *id);
                }
            }
        }
        let built = build_merged(&self.reader, canon, near, entry, merged, &by_id)?;
        let _ = self.inflight_cell.last.set(Arc::new(last));
        Ok(built)
    }

    /// Canon's build when `entry` is a view on canon's head and canon is already built: what
    /// `build_entry` may seed the view from.
    pub(crate) fn canon_for(&self, entry: &Entry) -> Option<&Arc<Built>> {
        if entry.name.is_some() && entry.base == self.canon_head {
            self.canon.built_ok()
        } else {
            None
        }
    }

    /// Canon's build when `entry` is another scope and canon is built: what `build_entry`
    /// shares every unchanged block with, so no scope off canon holds a private copy of the
    /// whole project.
    pub(crate) fn near_for(&self, entry: &Entry) -> Option<&Arc<Built>> {
        if std::ptr::eq(&*self.canon, entry) {
            None
        } else {
            self.canon.built_ok()
        }
    }
}

/// The materialization of store state `snap`: moved from `near`'s (canon's build) when there
/// is one, which reads only the blocks that differ, else built from every block.
fn materialize(
    reader: &StoreReader,
    near: Option<&Built>,
    snap: rdy_model::StateSnapshot,
) -> Result<Materialized, RdyError> {
    match near {
        Some(c) => Ok(c.m.moved_to(&snap, |v| reader.get_block(v))?),
        None => {
            let blocks = reader.blocks(&snap)?;
            Ok(Materialized::build(snap, blocks))
        }
    }
}

/// The domain of [`candidate_head`].
const CANDIDATE_HEAD_DOMAIN: &[u8] = b"rdy-candidate-view-1\0";

/// The head an explicit candidate's view reads as: a hash of its base, name and changes. No op
/// in a store has it, so no read of the store's views can mistake it for one.
fn candidate_head(base: Option<Hash>, view: &str, changes: &[Hash]) -> Hash {
    let mut bytes = CANDIDATE_HEAD_DOMAIN.to_vec();
    bytes.extend_from_slice(&base.map_or([0; 32], |h| h.0));
    bytes.extend_from_slice(&(view.len() as u64).to_le_bytes());
    bytes.extend_from_slice(view.as_bytes());
    for c in changes {
        bytes.extend_from_slice(&c.0);
    }
    Hash::of(&bytes)
}

/// Builds `entry` from what it captured (never from the store's current heads). `canon` is
/// canon's build, given only when `entry` is a view whose base is canon's head and canon is
/// built (`ReadState::canon_for`); `near` is canon's build whenever `entry` is another scope
/// and canon is built (`ReadState::near_for`), which a build from a store state shares its
/// unchanged blocks with; `merged` replaces the merge of the entry's changes.
pub(crate) fn build_entry(
    reader: &StoreReader,
    _pack: &Pack,
    canon: Option<&Built>,
    near: Option<&Built>,
    entry: &Entry,
    merged: Option<Merged>,
) -> Result<Built, RdyError> {
    let canon = canon.filter(|_| entry.name.is_some());
    if entry.included.is_empty() {
        if let Some(c) = canon {
            // a view with nothing included floats on canon: share its build
            return Ok(Built::new(Arc::clone(&c.m), Arc::new(vec![])));
        }
        let snap = reader.state_of(entry.base)?;
        return Ok(Built::new(
            Arc::new(materialize(reader, near, snap)?),
            Arc::new(vec![]),
        ));
    }
    // the changes the entry captured, read by hash (content-addressed, so safe from any state)
    let (merged, changes) = match merged {
        Some(m) => (m, HashMap::new()),
        None => {
            let list = entry
                .included
                .iter()
                .map(|c| reader.change(c))
                .collect::<Result<Vec<Change>, _>>()?;
            let merged = reader.merge_onto(entry.base, &reader.state_of(entry.base)?, &list)?;
            let by_id: HashMap<Hash, Change> = entry.included.iter().copied().zip(list).collect();
            (merged, by_id)
        }
    };
    build_merged(reader, canon, near, entry, merged, &changes)
}

/// `build_entry` once the merge is known: seeded from canon's build when there is one and the
/// merge is clean, else built from the merged state (moved from `near` when given). `changes`
/// holds the changes already read (any other is read by hash).
fn build_merged(
    reader: &StoreReader,
    canon: Option<&Built>,
    near: Option<&Built>,
    entry: &Entry,
    merged: Merged,
    changes: &HashMap<Hash, Change>,
) -> Result<Built, RdyError> {
    let canon = canon.filter(|_| entry.name.is_some());
    let m = match canon {
        Some(c) if merged.conflicts.is_empty() => {
            let mut m: Option<Materialized> = None;
            for id in &merged.order {
                let read;
                let change = match changes.get(id) {
                    Some(c) => c,
                    None => {
                        read = reader.change(id)?;
                        &read
                    }
                };
                m = Some(m.as_ref().unwrap_or(&c.m).with(&change.ops));
            }
            m.map(Arc::new).unwrap_or_else(|| Arc::clone(&c.m))
        }
        _ => Arc::new(materialize(reader, near, merged.state)?),
    };
    // the blocks of removed content a pull's replay left out (D-FNRXT)
    let mut conflicts = merged.conflicts;
    let removed = crate::sync_redaction::removal_conflicts(
        reader,
        &entry.included,
        changes,
        &|b| m.version_of(b),
        &conflicts,
        false,
    )?;
    if !removed.is_empty() {
        conflicts.extend(removed);
        conflicts.sort_by(|a, b| a.block.cmp(&b.block));
    }
    Ok(Built::new(m, Arc::new(conflicts)))
}

/// Tests only: which cells [`ReadState::emptied_for_tests`] empties.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CellKind {
    TensionSet,
    Graphs,
    Builds,
    Materializations,
}

impl ReadState {
    /// Test hook (r7002): the labels of this state's coverage memo (`canon`, `inflight`,
    /// `view/<name>`): those it worked out, oldest first, and those it may carry from.
    #[doc(hidden)]
    pub fn coverage_labels_for_tests(&self) -> (Vec<String>, Vec<String>) {
        self.coverage_memo.labels()
    }

    /// Test hook (r7002): a weak handle on each coverage memo entry of `label` this state
    /// holds: the one it worked out first, then the one it may carry from. A handle that no
    /// longer upgrades is an entry nothing holds.
    #[doc(hidden)]
    pub fn coverage_entries_for_tests(
        &self,
        label: &str,
    ) -> Vec<std::sync::Weak<dyn std::any::Any + Send + Sync>> {
        self.coverage_memo.weak_entries(label)
    }

    /// Tests only: the cell kinds a state holds, as [`ReadState::emptied_for_tests`] names them.
    /// - `tension set`: the event-derived tension set, and the tension inputs each build
    ///   memoises (canon's tension index and the canon part);
    /// - `graphs`: each build's block graph, and the coordination graph;
    /// - `builds`: what each build derives besides its graph and its tension inputs (the tree,
    ///   the lexicon, the vector weights, the structural layer, the mention scans, canon's store
    ///   state, the deletes of a canon built in memory), and each entry's memoised conflict count
    ///   and touched blocks;
    /// - `materializations`: each scope's build itself, its materialization and its conflicts
    ///   (the build cells emptied), and the in-flight scope's cell.
    #[doc(hidden)]
    pub const CELL_KINDS: [&'static str; 4] =
        ["tension set", "graphs", "builds", "materializations"];

    /// Test hook: a copy of this state with the cells of kind `kind` (one of
    /// [`ReadState::CELL_KINDS`]) empty, and every other cell, cache and value shared with this
    /// state; with no kind, a copy that keeps every cell. A build or entry two scopes share
    /// stays shared in the copy. A test publishes the copy in this state's place and reads the
    /// bytes dropping this state frees as the bytes that kind alone held (after a copy with
    /// none, which frees only what a copy does not take: the memos, which it starts empty). No
    /// result changes: each empty cell is built again on its next read.
    #[doc(hidden)]
    pub fn emptied_for_tests(&self, kind: Option<&str>) -> ReadState {
        let kind = kind.map(|k| match k {
            "tension set" => CellKind::TensionSet,
            "graphs" => CellKind::Graphs,
            "builds" => CellKind::Builds,
            "materializations" => CellKind::Materializations,
            other => panic!("no cell kind {other:?}: {:?}", ReadState::CELL_KINDS),
        });
        let empties = |k: CellKind| kind == Some(k);
        let mut builts: HashMap<*const Built, Arc<Built>> = HashMap::new();
        let mut entries: HashMap<*const Entry, Arc<Entry>> = HashMap::new();
        /// `cell`'s value shared, or an empty cell.
        fn kept<T: Clone>(cell: &OnceLock<T>, empty: bool) -> OnceLock<T> {
            if empty { OnceLock::new() } else { cell.clone() }
        }
        let mut copy_built = |b: &Arc<Built>| -> Arc<Built> {
            Arc::clone(builts.entry(Arc::as_ptr(b)).or_insert_with(|| {
                Arc::new(Built {
                    m: Arc::clone(&b.m),
                    conflicts: Arc::clone(&b.conflicts),
                    graph: kept(&b.graph, empties(CellKind::Graphs)),
                    tree: kept(&b.tree, empties(CellKind::Builds)),
                    lexicon: kept(&b.lexicon, empties(CellKind::Builds)),
                    weights: kept(&b.weights, empties(CellKind::Builds)),
                    structural: kept(&b.structural, empties(CellKind::Builds)),
                    structural_from: kept(&b.structural_from, empties(CellKind::Builds)),
                    mentions: Mutex::new(if empties(CellKind::Builds) {
                        vec![]
                    } else {
                        b.mentions.lock().unwrap_or_else(|e| e.into_inner()).clone()
                    }),
                    tension_index: kept(&b.tension_index, empties(CellKind::TensionSet)),
                    tension_canon: kept(&b.tension_canon, empties(CellKind::TensionSet)),
                    snapshot: kept(&b.snapshot, empties(CellKind::Builds)),
                    deletes: kept(&b.deletes, empties(CellKind::Builds)),
                })
            }))
        };
        let mut copy_entry = |e: &Arc<Entry>| -> Arc<Entry> {
            if let Some(c) = entries.get(&Arc::as_ptr(e)) {
                return Arc::clone(c);
            }
            let cell = match e.cell.get() {
                _ if empties(CellKind::Materializations) => OnceLock::new(),
                Some(Ok(b)) => OnceLock::from(Ok(copy_built(b))),
                Some(Err(err)) => OnceLock::from(Err(err.clone())),
                None => OnceLock::new(),
            };
            let builds = empties(CellKind::Builds);
            let c = Arc::new(Entry {
                name: e.name.clone(),
                base: e.base,
                head: e.head.clone(),
                included: Arc::clone(&e.included),
                cell,
                conflict_count: kept(&e.conflict_count, builds),
                touched: kept(&e.touched, builds),
                of_landing: e.of_landing,
            });
            entries.insert(Arc::as_ptr(e), Arc::clone(&c));
            c
        };
        let canon = copy_entry(&self.canon);
        let mut views = self.views.clone();
        for (name, e) in self.views.iter() {
            views.insert(name.clone(), copy_entry(e));
        }
        let inflight_cell = if empties(CellKind::Materializations) {
            Arc::default()
        } else {
            Arc::new(InflightCell {
                set: self.inflight_cell.set.clone(),
                entry: match self.inflight_cell.entry.get() {
                    Some(Ok(e)) => OnceLock::from(Ok(copy_entry(e))),
                    Some(Err(err)) => OnceLock::from(Err(err.clone())),
                    None => OnceLock::new(),
                },
                last: self.inflight_cell.last.clone(),
            })
        };
        ReadState {
            seq: self.seq,
            features: Arc::clone(&self.features),
            check_records: self.check_records,
            canon_head: self.canon_head,
            canon,
            views,
            tags: Arc::clone(&self.tags),
            pack: Arc::clone(&self.pack),
            areas: Arc::clone(&self.areas),
            rules: self.rules.clone(),
            root: Arc::clone(&self.root),
            reads_files: self.reads_files,
            explicit_base: self.explicit_base,
            name: Arc::clone(&self.name),
            description: self.description.clone(),
            require_up_to_date: self.require_up_to_date,
            idle_days: self.idle_days,
            coverage_target: self.coverage_target,
            coverage_gate: self.coverage_gate,
            propose_cadence: self.propose_cadence,
            propose_changes: self.propose_changes,
            decisions_home: self.decisions_home.clone(),
            site_base_path: self.site_base_path.clone(),
            reader: self.reader.clone(),
            as_of: Arc::clone(&self.as_of),
            vpos: Arc::clone(&self.vpos),
            proposal_touched: self.proposal_touched.clone(),
            canon_step_cache: Arc::clone(&self.canon_step_cache),
            inflight_cell,
            coord_heads: Arc::clone(&self.coord_heads),
            foreign: Arc::clone(&self.foreign),
            plan_heads: self.plan_heads.clone(),
            retirement_origins: Arc::clone(&self.retirement_origins),
            coord: kept(&self.coord, empties(CellKind::Graphs)),
            tensions: if empties(CellKind::TensionSet) {
                Arc::default()
            } else {
                Arc::clone(&self.tensions)
            },
            dismissals: Arc::clone(&self.dismissals),
            mention_dismissals: Arc::clone(&self.mention_dismissals),
            semantic: Arc::clone(&self.semantic),
            lease_ttl_ms: self.lease_ttl_ms,
            coverage_memo: Default::default(),
            memo: Default::default(),
            history: Arc::clone(&self.history),
            detectors: self.detectors,
            error: self.error.clone(),
        }
    }

    /// The name of the project as a site shows it, as parsed when this state was published.
    pub fn project_name(&self) -> String {
        self.name.to_string()
    }

    /// The config's `description`, when it had a non-empty one when this state was published.
    pub fn project_description(&self) -> Option<String> {
        self.description.as_deref().map(str::to_string)
    }
}

#[cfg(feature = "qa-memory-census")]
impl AsOfCache {
    /// Notes the entry a push onto the full `lru` is about to drop. A dead one is forgotten at
    /// the next push or census, so nothing is kept for an entry nobody holds.
    fn census_evicting(&self, lru: &VecDeque<(Hash, Arc<Entry>)>) {
        let mut evicted = self.evicted.lock().unwrap_or_else(|e| e.into_inner());
        evicted.retain(|w| w.strong_count() > 0);
        if lru.len() >= AS_OF_CACHE_ENTRIES
            && let Some((_, oldest)) = lru.front()
        {
            evicted.push(Arc::downgrade(oldest));
        }
    }

    /// QA only: the dropped entries something still holds.
    pub(crate) fn census_evicted(&self) -> Vec<Arc<Entry>> {
        let mut evicted = self.evicted.lock().unwrap_or_else(|e| e.into_inner());
        evicted.retain(|w| w.strong_count() > 0);
        evicted
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect()
    }

    /// QA only: how often the lists were cleared.
    pub(crate) fn census_clears(&self) -> u64 {
        self.clears.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(test)]
mod redaction_tests;
