//! The tension set of a published state: the canon part (memoised per canon build for the
//! state's own detectors) and the in-flight part, built on first read.
use super::index::{DetectCx, Write, Writes, canon_index_in, canon_index_of};
use super::{DetectScope, Detector, SideRef, Tension, TensionStatus, tension_from, tension_label};
use crate::error::*;
use crate::gate::applied_ops;
use crate::read_state::memo::LandingKey;
use crate::views::clip;
use crate::{InflightSet, RdyError, ReadState, Scope};
use imbl::ordmap::DiffItem;
use imbl::{OrdMap, OrdSet};
use rdy_model::{Block, BlockId, Change, Hash, Op, decision};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

/// The canon part of a tension set (FW-CH6): the tensions whose sides are all canon, by id,
/// with their index by block. Memoised per canon build and shared by every set built on it, so
/// a build does not copy it and a diff between two such sets skips it.
#[derive(Clone, Debug, Default)]
pub struct CanonPart {
    tensions: OrdMap<Hash, Arc<Tension>>,
    by_block: OrdMap<BlockId, OrdSet<Hash>>,
    /// Canon's shingle index (restatement drift) when the run that found the part built it:
    /// a landing's carry starts the new canon's from it ([`super::drift::carry_shingles`]).
    shingles: Option<Arc<super::drift::ShingleIndex>>,
}

impl CanonPart {
    /// The part of `tensions` (a repeated id keeps the first).
    fn of(tensions: impl IntoIterator<Item = Arc<Tension>>) -> CanonPart {
        let mut part = CanonPart::default();
        for t in tensions {
            if part.tensions.contains_key(&t.id) {
                continue;
            }
            for b in t.blocks() {
                part.by_block.entry(b).or_default().insert(t.id);
            }
            part.tensions.insert(t.id, t);
        }
        part
    }

    /// This part with `tensions` added (a repeated id keeps the first; structure shared).
    fn with(&self, tensions: impl IntoIterator<Item = Arc<Tension>>) -> CanonPart {
        let mut part = self.clone();
        for t in tensions {
            if part.tensions.contains_key(&t.id) {
                continue;
            }
            for b in t.blocks() {
                part.by_block.entry(b).or_default().insert(t.id);
            }
            part.tensions.insert(t.id, t);
        }
        part
    }

    /// This part less the tensions with an id in `ids` (structure shared).
    fn without(&self, ids: &BTreeSet<Hash>) -> CanonPart {
        let mut part = self.clone();
        for id in ids {
            let Some(t) = part.tensions.remove(id) else {
                continue;
            };
            for b in t.blocks() {
                if let Some(set) = part.by_block.get_mut(&b) {
                    set.remove(id);
                    if set.is_empty() {
                        part.by_block.remove(&b);
                    }
                }
            }
        }
        part
    }
}

/// The event-derived tensions of one state, by id: the canon part (shared) and the in-flight
/// part, with indexes by block and by change. The two parts never share an id: an in-flight
/// tension has a change side, a canon one none.
#[derive(Clone, Debug, Default)]
pub struct TensionSet {
    canon: Arc<CanonPart>,
    /// The in-flight part.
    tensions: OrdMap<Hash, Arc<Tension>>,
    by_block: OrdMap<BlockId, OrdSet<Hash>>,
    by_change: OrdMap<Hash, OrdSet<Hash>>,
    /// The in-flight writes the set was built from.
    writes: Arc<Writes>,
}

/// The entries of two maps with disjoint keys, by key.
fn merged<'a>(
    a: &'a OrdMap<Hash, Arc<Tension>>,
    b: &'a OrdMap<Hash, Arc<Tension>>,
) -> impl Iterator<Item = &'a Arc<Tension>> {
    let (mut a, mut b) = (a.iter().peekable(), b.iter().peekable());
    std::iter::from_fn(move || match (a.peek(), b.peek()) {
        (Some((x, _)), Some((y, _))) if x <= y => a.next().map(|(_, t)| t),
        (Some(_), Some(_)) | (None, Some(_)) => b.next().map(|(_, t)| t),
        (Some(_), None) => a.next().map(|(_, t)| t),
        (None, None) => None,
    })
}

impl TensionSet {
    /// The set of the canon part `canon` and the in-flight tensions `inflight`, built from
    /// `writes`: a repeated id keeps the first.
    fn of(
        canon: Arc<CanonPart>,
        inflight: impl IntoIterator<Item = Arc<Tension>>,
        writes: Arc<Writes>,
    ) -> TensionSet {
        let mut set = TensionSet {
            canon,
            writes,
            ..TensionSet::default()
        };
        for t in inflight {
            set.insert(t);
        }
        set
    }

    /// Adds in-flight tension `t` unless its id is in the set already; true if it was added.
    fn insert(&mut self, t: Arc<Tension>) -> bool {
        if self.tensions.contains_key(&t.id) || self.canon.tensions.contains_key(&t.id) {
            return false;
        }
        for b in t.blocks() {
            self.by_block.entry(b).or_default().insert(t.id);
        }
        for s in &t.sides {
            if let SideRef::Change(c) = s {
                self.by_change.entry(*c).or_default().insert(t.id);
            }
        }
        self.tensions.insert(t.id, t);
        true
    }

    /// Removes in-flight tension `id` and its index entries; true if it was in the set.
    fn remove(&mut self, id: &Hash) -> bool {
        let Some(t) = self.tensions.remove(id) else {
            return false;
        };
        for b in t.blocks() {
            if let Some(ids) = self.by_block.get_mut(&b) {
                ids.remove(id);
                if ids.is_empty() {
                    self.by_block.remove(&b);
                }
            }
        }
        for side in &t.sides {
            if let SideRef::Change(c) = side
                && let Some(ids) = self.by_change.get_mut(c)
            {
                ids.remove(id);
                if ids.is_empty() {
                    self.by_change.remove(c);
                }
            }
        }
        true
    }

    pub fn len(&self) -> usize {
        self.canon.tensions.len() + self.tensions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every tension, by id.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Tension>> {
        merged(&self.canon.tensions, &self.tensions)
    }

    pub fn get(&self, id: &Hash) -> Option<&Arc<Tension>> {
        self.tensions
            .get(id)
            .or_else(|| self.canon.tensions.get(id))
    }

    /// The in-flight writes the set was built from.
    pub fn writes(&self) -> &Arc<Writes> {
        &self.writes
    }

    /// Whether tension `id` came from the canon part (every side canon).
    pub fn from_canon(&self, id: &Hash) -> bool {
        self.canon.tensions.contains_key(id)
    }

    /// Whether this set and `other` share their canon part (built on one canon build).
    pub(crate) fn shares_canon(&self, other: &TensionSet) -> bool {
        Arc::ptr_eq(&self.canon, &other.canon)
    }

    /// The tensions with an id in `ids`, by id.
    fn by_ids<'a>(&self, ids: impl IntoIterator<Item = &'a Hash>) -> Vec<Arc<Tension>> {
        let ids: BTreeSet<&Hash> = ids.into_iter().collect();
        ids.into_iter()
            .filter_map(|id| self.get(id).cloned())
            .collect()
    }

    /// The tensions that involve block `b`, by id.
    pub fn involving_block(&self, b: &BlockId) -> Vec<Arc<Tension>> {
        self.by_ids(
            self.canon
                .by_block
                .get(b)
                .into_iter()
                .flatten()
                .chain(self.by_block.get(b).into_iter().flatten()),
        )
    }

    /// The tensions that involve any of `blocks`, each once, by id.
    pub(crate) fn involving_blocks<'a>(
        &self,
        blocks: impl IntoIterator<Item = &'a BlockId>,
    ) -> Vec<Arc<Tension>> {
        let mut ids: BTreeSet<&Hash> = BTreeSet::new();
        for b in blocks {
            ids.extend(self.canon.by_block.get(b).into_iter().flatten());
            ids.extend(self.by_block.get(b).into_iter().flatten());
        }
        ids.into_iter()
            .filter_map(|id| self.get(id).cloned())
            .collect()
    }

    /// The tensions with change `c` as a side, by id (in-flight ones only).
    pub fn involving_change(&self, c: &Hash) -> Vec<Arc<Tension>> {
        self.by_ids(self.by_change.get(c).into_iter().flatten())
    }

    /// The tension `text` names: `tn-` and a hex prefix, or the prefix alone (at least 6 hex
    /// digits), matching exactly one tension.
    pub fn resolve(&self, text: &str) -> Result<Arc<Tension>, RdyError> {
        resolve_among(self.iter(), text)
    }

    /// The tensions `newer` has that this set has not (opened), and those this set has that
    /// `newer` has not (resolved), each by id. The structure a carry shares with the set it
    /// started from is skipped, and so is a canon part both sets share, so the cost follows
    /// what changed, not the size of the sets. Also how many entries the diff examined.
    pub fn diff(&self, newer: &TensionSet) -> (Vec<Arc<Tension>>, Vec<Arc<Tension>>) {
        let d = self.diff_counted(newer);
        (d.opened, d.resolved)
    }

    /// `diff`, with the number of entries it examined.
    fn diff_counted(&self, newer: &TensionSet) -> TensionDelta {
        let mut d = TensionDelta::default();
        let mut parts = vec![(&self.tensions, &newer.tensions)];
        d.examined = self.tensions.len() + newer.tensions.len();
        if !self.shares_canon(newer) {
            parts.push((&self.canon.tensions, &newer.canon.tensions));
            d.examined += self.canon.tensions.len() + newer.canon.tensions.len();
        }
        for (old, new) in parts {
            for item in old.diff(new) {
                match item {
                    DiffItem::Add(_, t) => d.opened.push(Arc::clone(t)),
                    DiffItem::Remove(_, t) => d.resolved.push(Arc::clone(t)),
                    // one id is one tension: same kind, sides and involved items
                    DiffItem::Update { .. } => {}
                }
            }
        }
        d.opened.sort_by_key(|t| t.id);
        d.resolved.sort_by_key(|t| t.id);
        d
    }

    /// The tensions this set and `newer` differ in, as (here, in `newer`) pairs: one opened
    /// (`None`, `Some`), one resolved (`Some`, `None`), or one id whose tension differs (both).
    /// As in `diff`, the structure the two sets share is skipped, and so is a canon part they
    /// share (perf4: a carry of the coverage issues reads it).
    pub(crate) fn changed<'a>(&'a self, newer: &'a TensionSet) -> Vec<TensionChange<'a>> {
        let mut parts = vec![(&self.tensions, &newer.tensions)];
        if !self.shares_canon(newer) {
            parts.push((&self.canon.tensions, &newer.canon.tensions));
        }
        let mut out = vec![];
        for (old, new) in parts {
            for item in old.diff(new) {
                match item {
                    DiffItem::Add(_, t) => out.push((None, Some(t))),
                    DiffItem::Remove(_, t) => out.push((Some(t), None)),
                    DiffItem::Update { old, new } => {
                        if !Arc::ptr_eq(old.1, new.1) && old.1 != new.1 {
                            out.push((Some(old.1), Some(new.1)));
                        }
                    }
                }
            }
        }
        out
    }

    /// The same opened and resolved lists as `diff`, found from what a step can touch: the
    /// tensions with one of `changes` as a side and those that involve one of `blocks`, in
    /// either set, each checked against the other. Exact only when every tension the step
    /// opened or resolved involves one of them: `newer` is this set carried across the one
    /// change in `changes`, and `blocks` are the blocks the carry re-detected around (its seeds
    /// and every detector's reach: a carry only adds or removes tensions around them). `tension_delta` checks that before it calls this. Its cost follows
    /// those tensions, not the size of the sets.
    pub fn diff_scoped(
        &self,
        newer: &TensionSet,
        changes: &[Hash],
        blocks: &BTreeSet<BlockId>,
    ) -> TensionDelta {
        let mut candidates: BTreeSet<Hash> = BTreeSet::new();
        for set in [self, newer] {
            for c in changes {
                candidates.extend(set.by_change.get(c).into_iter().flatten().copied());
            }
            for b in blocks {
                candidates.extend(set.by_block.get(b).into_iter().flatten().copied());
                candidates.extend(set.canon.by_block.get(b).into_iter().flatten().copied());
            }
        }
        let mut delta = TensionDelta {
            examined: candidates.len(),
            ..TensionDelta::default()
        };
        for id in &candidates {
            match (self.get(id), newer.get(id)) {
                (None, Some(t)) => delta.opened.push(Arc::clone(t)),
                (Some(t), None) => delta.resolved.push(Arc::clone(t)),
                _ => {}
            }
        }
        delta
    }
}

/// One tension two sets differ in: (in the older set, in the newer one).
pub(crate) type TensionChange<'a> = (Option<&'a Arc<Tension>>, Option<&'a Arc<Tension>>);

/// What a step did to the tension set: the tensions it opened and those it resolved, by id.
#[derive(Clone, Debug, Default)]
pub struct TensionDelta {
    pub opened: Vec<Arc<Tension>>,
    pub resolved: Vec<Arc<Tension>>,
    /// How many tensions were looked at to find them (every tension of both sets, for a full
    /// diff).
    pub examined: usize,
}

/// What the step from `before` to `after` did to the tension set. `changes` are the changes
/// the step added or removed (`None` for a rebase or a moved base). Only when `after`'s set was
/// carried from `before`'s across the one change in `changes` are just the tensions around it
/// and the blocks the carry re-detected around read (`diff_scoped`). Every other step diffs the two sets whole: a commit that
/// does not carry (a delete, a structural update, a move, a lifecycle change) and a view op
/// (its state builds the set again) can open or resolve tensions away from the change and its
/// blocks, for example an area overlap that a deleted `affects` target gave.
pub fn tension_delta(
    before: &ReadState,
    after: &ReadState,
    changes: Option<&[Hash]>,
) -> Result<TensionDelta, RdyError> {
    let (old, new) = (before.tensions()?, after.tensions()?);
    match changes {
        Some([change]) if after.tensions_carried_from(&old, change) => {
            let blocks = match after.tensions.around.get() {
                Some(b) => b.clone(),
                None => seeds_of(after, change)?,
            };
            Ok(old.diff_scoped(&new, &[*change], &blocks))
        }
        _ => Ok(old.diff_counted(&new)),
    }
}

/// The one tension of `tensions` that `text` names: `tn-` and a hex prefix, or the prefix alone
/// (at least 6 hex digits).
pub(crate) fn resolve_among<'a>(
    tensions: impl IntoIterator<Item = &'a Arc<Tension>>,
    text: &str,
) -> Result<Arc<Tension>, RdyError> {
    find_among(tensions, text)?.ok_or_else(|| no_tension(text))
}

/// `E_NOT_FOUND` for a tension `text` names that no list holds.
pub(crate) fn no_tension(text: &str) -> RdyError {
    RdyError::new(
        E_NOT_FOUND,
        format!("no tension {}", clip(text)),
        "rdy_tensions lists them; a tension whose side changed has a new id",
    )
}

/// The lowercase hex of a tension id `text` (`tn-` and 6 to 64 hex digits, or the hex alone),
/// or `None` when `text` is no tension id.
pub(crate) fn tension_hex(text: &str) -> Option<String> {
    let hex = text
        .strip_prefix("tn-")
        .unwrap_or(text)
        .to_ascii_lowercase();
    ((6..=64).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

/// The tensions of `tensions` whose id starts with `hex`.
pub(crate) fn matching<'a>(
    tensions: impl IntoIterator<Item = &'a Arc<Tension>>,
    hex: &str,
) -> impl Iterator<Item = &'a Arc<Tension>> {
    tensions
        .into_iter()
        .filter(move |t| t.id.to_string().starts_with(hex))
}

/// The tension of `tensions` that `text` names, or `None` when none matches (or `text` is no
/// tension id); `E_NOT_FOUND` when several match.
pub(crate) fn find_among<'a>(
    tensions: impl IntoIterator<Item = &'a Arc<Tension>>,
    text: &str,
) -> Result<Option<Arc<Tension>>, RdyError> {
    let Some(hex) = tension_hex(text) else {
        return Ok(None);
    };
    let found: Vec<&Arc<Tension>> = matching(tensions, &hex).collect();
    match found.as_slice() {
        [] => Ok(None),
        [t] => Ok(Some(Arc::clone(t))),
        many => Err(ambiguous(text, many.iter().copied())),
    }
}

/// `E_NOT_FOUND` for a tension `text` names that several tensions (`many`) match.
pub(crate) fn ambiguous<'a>(
    text: &str,
    many: impl ExactSizeIterator<Item = &'a Arc<Tension>>,
) -> RdyError {
    let n = many.len();
    RdyError::new(
        E_NOT_FOUND,
        format!("tension {} is ambiguous ({n} tensions)", clip(text)),
        format!(
            "use more characters: it matches {}",
            many.take(5)
                .map(|t| tension_label(&t.id))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )
}

thread_local! {
    /// This thread's count of full tension-set builds (`ReadState::tensions` with no carry).
    static FULL_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn count_full_build() {
    FULL_BUILDS.with(|c| c.set(c.get() + 1));
}

thread_local! {
    /// This thread's count of full canon-part runs (every non-stored kind over all of canon).
    static CANON_RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// This thread's count of full canon-part runs so far (a canon build's part found by running
/// every non-stored kind over all of canon, not carried across a landing). A test reads the
/// difference over a call.
#[doc(hidden)]
pub fn canon_part_runs() -> u64 {
    CANON_RUNS.with(std::cell::Cell::get)
}

thread_local! {
    /// This thread's landing detections (see `landing_detections_for_tests`).
    static LANDING_DETECTIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Tests only: this thread's landing detections so far (each run of the detectors over the
/// canon a proposal's landing would give, `ReadState::landing_tensions` and its forms). A test
/// reads the difference over a call.
#[doc(hidden)]
pub fn landing_detections_for_tests() -> u64 {
    LANDING_DETECTIONS.with(std::cell::Cell::get)
}

thread_local! {
    /// Whether a publish on this thread may keep the landing detections of the state before
    /// (see `landing_reuse_for_tests`); on unless a test turns it off.
    static LANDING_REUSE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Tests only: lets a publish on this thread keep the landing detections of the state before
/// when nothing they read moved (`on`, the default), or makes every state detect afresh (off).
/// Returns the setting before.
#[doc(hidden)]
pub fn landing_reuse_for_tests(on: bool) -> bool {
    LANDING_REUSE.with(|r| r.replace(on))
}

/// Whether a publish on this thread may keep the landing detections of the state before.
pub(crate) fn landing_reuse() -> bool {
    LANDING_REUSE.with(std::cell::Cell::get)
}

/// This thread's count of full tension-set builds so far (a state's set built without a
/// carry). A test reads the difference over a call to check that the call built no whole set.
#[doc(hidden)]
pub fn full_builds() -> u64 {
    FULL_BUILDS.with(std::cell::Cell::get)
}

/// A state's tension set, built on first read: carried from the state before when `carry` is
/// set (a commit) or `verdict` is (a verdict or an acceptance), else a full build.
#[derive(Default)]
pub(crate) struct TensionCell {
    pub(crate) set: OnceLock<Result<Arc<TensionSet>, RdyError>>,
    /// The state before's set, the change committed and its view: the first read carries.
    pub(crate) carry: Option<(Arc<TensionSet>, Hash, String)>,
    /// The state before's set and the blocks of the pairs a verdict or an acceptance wrote:
    /// the first read re-detects the stored kinds around them ([`verdict_carry`]).
    verdict: Option<(Arc<TensionSet>, Vec<BlockId>)>,
    /// The state before's set, after a view op (or a landing, with `landed`): the first read
    /// re-detects around the changes whose membership or views moved ([`step_carry`]).
    views: Option<Arc<TensionSet>>,
    /// The ops a landing applied to canon, with `views`: the first read also re-detects around
    /// the blocks they write and builds the canon part of the new canon ([`step_carry`]).
    landed: Option<Vec<Op>>,
    /// Whether the set was carried; set before `set` is.
    carried: OnceLock<bool>,
    /// The blocks a carry re-detected around (its seeds and every detector's reach); set
    /// before `carried` is.
    around: OnceLock<BTreeSet<BlockId>>,
}

impl TensionCell {
    /// An unbuilt cell whose first read carries `prev` across `change`, committed to `view`.
    pub(crate) fn carrying(prev: Arc<TensionSet>, change: Hash, view: String) -> TensionCell {
        TensionCell {
            carry: Some((prev, change, view)),
            ..TensionCell::default()
        }
    }

    /// An unbuilt cell whose first read carries `prev` across a verdict or an acceptance on
    /// pairs of `blocks` ([`verdict_carry`]).
    pub(crate) fn after_verdict(prev: Arc<TensionSet>, blocks: Vec<BlockId>) -> TensionCell {
        TensionCell {
            verdict: Some((prev, blocks)),
            ..TensionCell::default()
        }
    }

    /// Fills an unbuilt cell with `set`, the set of a state whose every input this cell's state
    /// shares (an `invalidate` of the logged state); a built cell keeps its own.
    pub(crate) fn keep(&self, set: Arc<TensionSet>) {
        let _ = self.set.get_or_init(|| {
            let _ = self.carried.set(false);
            Ok(set)
        });
    }

    /// An unbuilt cell whose first read carries `prev` across a view op on the same canon:
    /// changes that entered or left flight, or moved between views ([`step_carry`]).
    pub(crate) fn after_views(prev: Arc<TensionSet>) -> TensionCell {
        TensionCell {
            views: Some(prev),
            ..TensionCell::default()
        }
    }

    /// An unbuilt cell whose first read carries `prev` across a landing that applied `ops` to
    /// canon (and took its changes out of flight) ([`step_carry`]).
    pub(crate) fn after_landing(prev: Arc<TensionSet>, ops: Vec<Op>) -> TensionCell {
        TensionCell {
            views: Some(prev),
            landed: Some(ops),
            ..TensionCell::default()
        }
    }

    /// The set this cell's first read carries to, or `None` when it has no carry or its carry
    /// cannot run (another in-flight set) or fails; with the blocks a commit's carry re-detected
    /// around (none for a verdict's or a view op's).
    fn carried(&self, st: &ReadState) -> Option<(TensionSet, Option<BTreeSet<BlockId>>)> {
        if let Some((prev, change, view)) = &self.carry {
            let (set, around) = carry(st, prev, *change, view).ok()??;
            return Some((set, Some(around)));
        }
        if let Some(prev) = &self.views {
            return Some((step_carry(st, prev, self.landed.as_deref()).ok()??, None));
        }
        let (prev, blocks) = self.verdict.as_ref()?;
        Some((verdict_carry(st, prev, blocks).ok()??, None))
    }
}

/// The blocks a carry re-detects around for `change`: the blocks it writes, and the
/// `supersedes` and `revokes` targets of the decisions it writes (as written, and as they were).
pub(crate) fn seeds_of(st: &ReadState, change: &Hash) -> Result<BTreeSet<BlockId>, RdyError> {
    let mut seeds = BTreeSet::new();
    seeds_into(st, &st.reader().change(change)?, &mut seeds)?;
    Ok(seeds)
}

/// Adds to `seeds` the blocks [`seeds_of`] names for change `c`.
fn seeds_into(st: &ReadState, c: &Change, seeds: &mut BTreeSet<BlockId>) -> Result<(), RdyError> {
    seeds_of_ops(st, &c.ops, seeds)
}

/// Adds to `seeds` the blocks `ops` write and the `supersedes` and `revokes` targets of the
/// decisions they write (as written, and as they were).
fn seeds_of_ops(st: &ReadState, ops: &[Op], seeds: &mut BTreeSet<BlockId>) -> Result<(), RdyError> {
    let mut targets = |b: &Block| {
        if b.block_type == decision::DECISION {
            for name in [decision::SUPERSEDES, decision::REVOKES] {
                for l in b.links.get(name).into_iter().flatten() {
                    seeds.insert(l.target.clone());
                }
            }
        }
    };
    for op in ops {
        if let Op::Create { block } | Op::Update { block, .. } = op {
            targets(block);
        }
        if let Some(base) = op.base() {
            targets(&st.reader().get_block(&base)?);
        }
    }
    for op in ops {
        seeds.insert(op.block_id().clone());
    }
    Ok(())
}

/// The carry (tcar1): `prev`'s canon part (canon did not move); its in-flight part less every
/// tension that involves a seed, and less each kind's tensions that involve a block of its
/// [`Detector::reach`]; and what the state's detectors find in flight around the seeds and the
/// reach that involves one of them. With the blocks it re-detected around (seeds and every
/// reach). `None` when the state's in-flight set is not `prev`'s plus `change`, or when the
/// change writes more blocks than were in flight ([`too_many`]: a full build costs less). It starts from a
/// clone of `prev` (structure shared), so its cost follows the seeds' tensions, not the size of
/// the set.
fn carry(
    st: &ReadState,
    prev: &TensionSet,
    change: Hash,
    view: &str,
) -> Result<Option<(TensionSet, BTreeSet<BlockId>)>, RdyError> {
    let Some((seeds, writes)) = commit_step(st, prev, change, view)? else {
        return Ok(None);
    };
    let mut next = TensionSet {
        writes: Arc::clone(&writes),
        ..prev.clone()
    };
    // the canon part stays: canon did not move
    for seed in &seeds {
        for id in prev.by_block.get(seed).into_iter().flatten() {
            next.remove(id);
        }
    }
    let cx = DetectCx::new(st, &writes, canon_index_of(st)?, DetectScope::Inflight);
    let mut around_all = seeds.clone();
    for d in st.detectors {
        let reach = d.reach(&cx, &seeds)?;
        for b in reach.difference(&seeds) {
            for id in prev.by_block.get(b).into_iter().flatten() {
                if prev.tensions.get(id).is_some_and(|t| t.kind == d.kind()) {
                    next.remove(id);
                }
            }
        }
        let mut around = seeds.clone();
        around.extend(reach);
        for t in detect_kept(st, &cx, *d, Some(&around))? {
            next.insert(t);
        }
        around_all.extend(around);
    }
    Ok(Some((next, around_all)))
}

/// The seeds a commit's carry re-detects around, and the writes after the commit.
type CommitSeeds = (BTreeSet<BlockId>, Arc<Writes>);

/// What [`carry`] re-detects around for `change`, committed to `view`: its seeds and the
/// writes after it; `None` when the carry does not run (the state's in-flight set is not
/// `prev`'s plus `change`, or the change writes more blocks than were in flight, [`too_many`]).
fn commit_step(
    st: &ReadState,
    prev: &TensionSet,
    change: Hash,
    view: &str,
) -> Result<Option<CommitSeeds>, RdyError> {
    if let Some(e) = &st.error {
        return Err(e.clone());
    }
    let set = st.inflight_set()?;
    if !prev.writes.extends_to(&set, &change) {
        return Ok(None);
    }
    let seeds = seeds_of(st, &change)?;
    // a change that writes more blocks than were in flight (an import into an empty flight)
    // re-detects nearly everything, and a seeded run over many seeds costs more than one full
    // run: build it in full
    if too_many(&seeds, &prev.writes) {
        return Ok(None);
    }
    let writes = Arc::new(prev.writes.with_change(st, change, view)?);
    Ok(Some((seeds, writes)))
}

/// Whether a step that commits `ops` (or takes them out of flight) may carry the tension set:
/// no op is a delete, no update writes a structural block (a rename or retitle moves every
/// descendant's path, and so its areas), and no update moves a block or changes its `lifecycle`
/// against its base (which every descendant's effective lifecycle reads). An unreadable base
/// never carries. See `Rdy::carries_tensions`.
pub(crate) fn ops_carry(
    pack: &rdy_schema::Pack,
    reader: &rdy_store::StoreReader,
    ops: &[Op],
) -> bool {
    let structural = |ty: Option<&str>| {
        ty.and_then(|t| pack.block_types.get(t))
            .is_some_and(|d| d.traits.contains(&rdy_schema::Trait::Structural))
    };
    let lifecycle = |b: &Block| {
        b.fields
            .get("lifecycle")
            .filter(|v| **v != rdy_model::FieldValue::Null)
            .cloned()
    };
    ops.iter().all(|op| match op {
        Op::Create { .. } => true,
        Op::Update { base, block } => {
            !structural(Some(&block.block_type))
                && reader.get_block(base).is_ok_and(|old| {
                    old.parent == block.parent && lifecycle(&old) == lifecycle(block)
                })
        }
        // a delete takes a block out of other blocks' reads that the seeds do not cover (an
        // `affects` target's path gives its deciders their areas), so it never carries
        Op::Delete { .. } => false,
    })
}

/// Whether the view-op step `changed` leaves every block outside its seeds as their
/// re-detection sees it. A change that only moved between views keeps the in-flight
/// materialization (it merges the distinct in-flight changes, whatever their views), so it
/// needs nothing more. A change that entered or left flight must commit ops that carry
/// ([`ops_carry`]), write no block with an in-flight delete, and create only fresh blocks: canon
/// does not hold them, no change ever deleted them, no other in-flight change writes them or
/// writes a block under them. Otherwise the step moves paths, areas or lifecycles of blocks no
/// seed covers, and the set is built in full. A failed read never carries.
fn views_step_carries(
    st: &ReadState,
    before: &Writes,
    after: &Writes,
    set: &InflightSet,
    changed: &BTreeSet<Hash>,
    landed: &BTreeSet<BlockId>,
) -> Result<bool, RdyError> {
    let moved: Vec<&Hash> = changed
        .iter()
        .filter(|c| before.change(c).is_some() != set.views_of.contains_key(*c))
        .collect();
    if moved.is_empty() {
        return Ok(true);
    }
    let reader = st.reader();
    let canon = st.materialized(&crate::Scope::Canon)?;
    let others = |w: &Write| !changed.contains(&w.change);
    let mut created: BTreeSet<BlockId> = BTreeSet::new();
    for c in moved {
        let change = reader.change(c)?;
        if !ops_carry(st.pack(), reader, &change.ops) {
            return Ok(false);
        }
        for op in &change.ops {
            let b = op.block_id();
            let on = before.on(b).iter().chain(after.on(b));
            let mut on = on.peekable();
            if on.peek().is_some() {
                let writes: Vec<&Arc<Write>> = on.collect();
                if writes.iter().any(|w| w.new.is_none()) {
                    return Ok(false);
                }
                if matches!(op, Op::Create { .. }) && writes.iter().any(|w| others(w)) {
                    return Ok(false);
                }
            }
            if let Op::Create { block } = op {
                // a landing's own creates are canon's now
                if canon.get(&block.id).is_some() && !landed.contains(&block.id) {
                    return Ok(false);
                }
                created.insert(block.id.clone());
            }
        }
    }
    if created.is_empty() {
        return Ok(true);
    }
    if reader.ever_deleted(created.iter())? {
        return Ok(false);
    }
    // a block under a created one, written by a change outside the step: its path moves
    let under = |w: &Arc<Write>| {
        others(w)
            && w.new
                .as_ref()
                .and_then(|b| b.parent.as_ref())
                .is_some_and(|p| created.contains(p))
    };
    Ok(!before.all().any(under) && !after.all().any(under))
}

/// Below this many seeds a step always carries: a seeded run that small costs little, whatever
/// the size of the set.
pub const CARRY_SEEDS_FLOOR: usize = 1_000;

/// Whether a step's `seeds` are more than [`CARRY_SEEDS_FLOOR`] and outnumber the blocks the
/// writes before it write (an import, a bulk include into a near-empty flight): re-detecting
/// around them reads nearly everything, and one full build costs less than the carry.
fn too_many(seeds: &BTreeSet<BlockId>, before: &Writes) -> bool {
    seeds.len() > CARRY_SEEDS_FLOOR && seeds.len() > before.blocks().count()
}

/// What [`step_carry`] does with a step.
enum ViewsStep {
    /// The step does not carry: the set is built in full.
    No,
    /// Nothing moved: the set is `prev`.
    Unchanged,
    /// The step's seeds and the writes after it: the carry re-detects around them.
    Carry {
        seeds: BTreeSet<BlockId>,
        writes: Arc<Writes>,
    },
}

/// The step of [`step_carry`] from `prev` to `st` (`landed`: a landing's ops): the changes whose
/// membership or views differ and the blocks the landed ops write give the seeds, as for a
/// commit; the writes move only on those changes.
fn views_step(
    st: &ReadState,
    prev: &TensionSet,
    landed: Option<&[Op]>,
) -> Result<ViewsStep, RdyError> {
    if let Some(e) = &st.error {
        return Err(e.clone());
    }
    let reader = st.reader();
    let set = st.inflight_set()?;
    let mut changed: BTreeSet<Hash> = prev
        .writes
        .changes()
        .filter(|f| set.views_of.get(&f.id) != Some(&f.views))
        .map(|f| f.id)
        .collect();
    changed.extend(
        set.changes
            .iter()
            .filter(|c| prev.writes.change(c).is_none()),
    );
    let mut seeds = BTreeSet::new();
    let mut landed_blocks = BTreeSet::new();
    if let Some(ops) = landed {
        if !ops_carry(st.pack(), reader, ops) {
            return Ok(ViewsStep::No);
        }
        let created: Vec<&BlockId> = ops
            .iter()
            .filter_map(|op| match op {
                Op::Create { block } => Some(&block.id),
                _ => None,
            })
            .collect();
        if reader.ever_deleted(created)? {
            return Ok(ViewsStep::No);
        }
        landed_blocks.extend(ops.iter().map(|op| op.block_id().clone()));
        seeds_of_ops(st, ops, &mut seeds)?;
        // a landing can make a deviation live or end one (repo links, D-8VJAZ): the local
        // blocks of every in-flight tension across projects are re-detected
        for t in prev.tensions.values().filter(|t| t.has_foreign()) {
            seeds.extend(t.blocks());
        }
    } else if changed.is_empty() {
        return Ok(ViewsStep::Unchanged);
    }
    for c in &changed {
        seeds_into(st, &reader.change(c)?, &mut seeds)?;
    }
    // a step that touches more blocks than were in flight (an import, a bulk include into an
    // empty flight) re-detects nearly everything around its seeds, and a seeded run over many
    // seeds costs more than one full run: build it in full
    if too_many(&seeds, &prev.writes) {
        return Ok(ViewsStep::No);
    }
    let writes = if changed.is_empty() {
        Arc::clone(&prev.writes)
    } else {
        Arc::new(prev.writes.with_changes(st, &set, &changed)?)
    };
    if !views_step_carries(st, &prev.writes, &writes, &set, &changed, &landed_blocks)? {
        return Ok(ViewsStep::No);
    }
    Ok(ViewsStep::Carry { seeds, writes })
}

/// The step carry (plan M2e2: a batch's moves are computed from its delta), after a view op or a
/// landing. `prev` was built on the state before, with the same coordination refs and the same
/// verdicts. A view op changed only which changes are in flight and in which views; a landing
/// (`landed`: the ops it applied to canon) also moved canon. The changes whose membership or
/// views differ, and the blocks the landed ops write, are the step; their blocks (and their
/// decisions' targets) are the seeds, as for a commit. The writes move only on the changes'
/// blocks ([`Writes::with_changes`]). The in-flight part drops every tension on a seed and each
/// kind's tensions on a block of its reach, read before and after the step (so a change that
/// left flight still names the groups its writes were in), and re-detects around the seeds,
/// the reach, and every block of a tension it dropped (a group that loses a member keeps the
/// rest). A landing's canon part is the new canon's, built as a full build builds it; a view
/// op's stays. Its in-flight cost follows the step, not the size of the set; when nothing
/// moved, it is `prev`. `None` when the step does not carry ([`views_step_carries`]; a
/// landing's ops as a commit's, [`ops_carry`]) or is too large ([`too_many`]): the set is
/// built in full.
fn step_carry(
    st: &ReadState,
    prev: &TensionSet,
    landed: Option<&[Op]>,
) -> Result<Option<TensionSet>, RdyError> {
    let (seeds, writes) = match views_step(st, prev, landed)? {
        ViewsStep::No => return Ok(None),
        ViewsStep::Unchanged => return Ok(Some(prev.clone())),
        ViewsStep::Carry { seeds, writes } => (seeds, writes),
    };
    let canon = match landed {
        Some(_) => canon_of_landing(st, &prev.canon, &seeds)?,
        None => Arc::clone(&prev.canon),
    };
    let mut next = TensionSet {
        canon,
        writes: Arc::clone(&writes),
        ..prev.clone()
    };
    let mut dropped: BTreeSet<BlockId> = BTreeSet::new();
    let mut drop_id = |next: &mut TensionSet, id: &Hash| {
        if let Some(t) = prev.tensions.get(id)
            && next.remove(id)
        {
            dropped.extend(t.blocks());
        }
    };
    for seed in &seeds {
        for id in prev.by_block.get(seed).into_iter().flatten() {
            drop_id(&mut next, id);
        }
    }
    let index = canon_index_of(st)?;
    let cx = DetectCx::new(st, &writes, Arc::clone(&index), DetectScope::Inflight);
    let before = DetectCx::new(st, &prev.writes, index, DetectScope::Inflight);
    let mut reaches = Vec::with_capacity(st.detectors.len());
    for d in st.detectors {
        let mut reach = d.reach(&cx, &seeds)?;
        reach.extend(d.reach(&before, &seeds)?);
        for b in reach.difference(&seeds) {
            for id in prev.by_block.get(b).into_iter().flatten() {
                if prev.tensions.get(id).is_some_and(|t| t.kind == d.kind()) {
                    drop_id(&mut next, id);
                }
            }
        }
        reaches.push(reach);
    }
    for (d, reach) in st.detectors.iter().zip(reaches) {
        let mut around = seeds.clone();
        around.extend(reach);
        around.extend(dropped.iter().cloned());
        for t in detect_kept(st, &cx, *d, Some(&around))? {
            next.insert(t);
        }
    }
    Ok(Some(next))
}

/// The step a first batch after open carries its tension set across (D-77GYQ): the carry its
/// next state's set would take from the state before's, had that state built its set.
#[derive(Clone, Debug)]
pub(crate) enum CarryStep {
    /// The set is the state before's (a tag, a proposal's own records, the reconcile after open).
    Same,
    /// A commit of `ops` to `view` as change `change` ([`carry`]).
    Commit {
        change: Hash,
        view: String,
        ops: Vec<Op>,
    },
    /// A view op, or a close of alternative members that keeps the sets' members
    /// ([`step_carry`]).
    Views,
    /// A landing, or a fast forward of canon, that applied `ops` ([`step_carry`]).
    Landed(Vec<Op>),
}

/// D-77GYQ: the sets of the step from `prev` to `next` around what the step moves, built with
/// no full build of either. P holds `prev`'s in-flight writes, every in-flight tension of `prev`
/// that involves a block the carry re-detects around (for a view op or a landing, also every
/// block of such a tension: the carry re-detects around the blocks of each tension it drops),
/// and, for a landing, `prev`'s whole canon part. The in-flight scope's seeded run finds every
/// tension that involves a seed, in any state, so P holds exactly `prev`'s tensions there. N is
/// the carry of P to `next`, the carry a later batch takes from the logged state's whole set.
/// Away from those blocks the carry keeps every tension as it was, so P and N differ exactly
/// where `prev`'s whole set and its carry differ. A landing needs `prev`'s whole canon part: the
/// canon form of restatement drift runs around seeds as `x` only, so a seeded run of `prev`
/// cannot name the drifts whose `y` the landing writes. `fresh` is the commit's check of the
/// blocks it creates against P's writes ([`Rdy::writes_fresh`](crate::Rdy)). `None` when the
/// step does not carry (a full build is needed), or it is a landing and `landed` is false.
pub(crate) fn seeded_pair(
    prev: &ReadState,
    next: &ReadState,
    step: &CarryStep,
    landed: bool,
    fresh: &dyn Fn(&TensionSet) -> bool,
) -> Result<Option<(TensionSet, TensionSet)>, RdyError> {
    if let Some(e) = prev.error.as_ref().or(next.error.as_ref()) {
        return Err(e.clone());
    }
    let ops = match step {
        CarryStep::Same => return Ok(None),
        CarryStep::Landed(_) if !landed => return Ok(None),
        CarryStep::Landed(ops) => Some(ops.as_slice()),
        CarryStep::Commit { .. } | CarryStep::Views => None,
    };
    let writes = Arc::new(Writes::build(prev, &*prev.inflight_set()?)?);
    // canon moves only with a landing, whose canon part carries from the whole part before
    let canon = match ops {
        Some(_) => canon_of(prev, prev.detectors, true)?,
        None => Arc::default(),
    };
    let bare = TensionSet {
        canon: Arc::clone(&canon),
        writes: Arc::clone(&writes),
        ..TensionSet::default()
    };
    let region = match step {
        CarryStep::Commit { change, view, .. } => {
            if !fresh(&bare) {
                return Ok(None);
            }
            let Some((seeds, after)) = commit_step(next, &bare, *change, view)? else {
                return Ok(None);
            };
            let cx = DetectCx::new(next, &after, canon_index_of(next)?, DetectScope::Inflight);
            let mut around = seeds.clone();
            for d in next.detectors {
                around.extend(d.reach(&cx, &seeds)?);
            }
            around
        }
        _ => match views_step(next, &bare, ops)? {
            ViewsStep::No => return Ok(None),
            ViewsStep::Unchanged => BTreeSet::new(),
            ViewsStep::Carry {
                seeds,
                writes: after,
            } => {
                let index = canon_index_of(next)?;
                let cx = DetectCx::new(next, &after, Arc::clone(&index), DetectScope::Inflight);
                let before = DetectCx::new(next, &writes, index, DetectScope::Inflight);
                let mut around = seeds.clone();
                for d in next.detectors {
                    around.extend(d.reach(&cx, &seeds)?);
                    around.extend(d.reach(&before, &seeds)?);
                }
                around
            }
        },
    };
    let cx = DetectCx::new(prev, &writes, canon_index_of(prev)?, DetectScope::Inflight);
    let mut found = detect_around(prev, &cx, &region)?;
    if !matches!(step, CarryStep::Commit { .. }) {
        let mut wider = region.clone();
        for t in &found {
            wider.extend(t.blocks());
        }
        if wider.len() > region.len() {
            found = detect_around(prev, &cx, &wider)?;
        }
    }
    let p = TensionSet::of(canon, found, writes);
    let n = match step {
        CarryStep::Commit { change, view, .. } => carry(next, &p, *change, view)?.map(|(s, _)| s),
        _ => step_carry(next, &p, ops)?,
    };
    Ok(n.map(|n| (p, n)))
}

/// What every detector of `st` finds in the scope `cx` reads that involves one of `blocks`.
fn detect_around(
    st: &ReadState,
    cx: &DetectCx<'_>,
    blocks: &BTreeSet<BlockId>,
) -> Result<Vec<Arc<Tension>>, RdyError> {
    let mut out = vec![];
    if blocks.is_empty() {
        return Ok(out);
    }
    for d in st.detectors {
        out.extend(detect_kept(st, cx, *d, Some(blocks))?);
    }
    Ok(out)
}

/// The tensions `d` finds in the scope `cx` reads (with `seeds`, those that involve a seed), as
/// the core keeps them in that scope.
fn detect_kept(
    st: &ReadState,
    cx: &DetectCx<'_>,
    d: &dyn Detector,
    seeds: Option<&BTreeSet<BlockId>>,
) -> Result<Vec<Arc<Tension>>, RdyError> {
    let mut found = vec![];
    d.detect(cx, seeds, &mut found)?;
    let devs = super::foreign::Deviations::cell();
    found
        .into_iter()
        .filter_map(|f| tension_from(st.pack(), d.own_severity(cx, &f), f, false, cx.scope()))
        .filter(|t| seeds.is_none_or(|s| involves_local(t, s)))
        .map(|t| super::foreign::mark(st, &devs, t).map(Arc::new))
        .collect()
}

/// Whether `t` involves a local block of `blocks` (a cited block is no local block).
fn involves_local(t: &Tension, blocks: &BTreeSet<BlockId>) -> bool {
    t.involved
        .iter()
        .any(|i| !i.side.is_foreign() && blocks.contains(&i.block))
}

/// The tensions `d` finds in a candidate's landing run `cx` ([`DetectCx::with_canon_groups`])
/// that involve a block of `around`, as the canon the landing would give keeps them: one with
/// a change side as the landing form keeps it, one of canon blocks only as canon keeps it.
fn detect_candidate(
    st: &ReadState,
    cx: &DetectCx<'_>,
    d: &dyn Detector,
    around: &BTreeSet<BlockId>,
) -> Result<Vec<Arc<Tension>>, RdyError> {
    let mut found = vec![];
    d.detect(cx, Some(around), &mut found)?;
    let devs = super::foreign::Deviations::cell();
    found
        .into_iter()
        .filter_map(|f| {
            let own = d.own_severity(cx, &f);
            let scope = if f
                .involved
                .iter()
                .any(|i| matches!(i.side, SideRef::Change(_)))
            {
                DetectScope::Inflight
            } else {
                DetectScope::Canon
            };
            tension_from(st.pack(), own, f, false, scope)
        })
        .filter(|t| involves_local(t, around))
        .map(|t| super::foreign::mark(st, &devs, t).map(Arc::new))
        .collect()
}

/// Whether `writes` were built from exactly the in-flight set `set`: the same changes, each in
/// the same views.
fn built_from(writes: &Writes, set: &crate::InflightSet) -> bool {
    set.changes.len() == writes.changes().count()
        && writes
            .changes()
            .all(|f| set.views_of.get(&f.id) == Some(&f.views))
}

/// The verdict carry (plan M2e1): after a verdict or an acceptance on pairs of `blocks`,
/// `prev` (whose in-flight writes must be the state's, else `None`: a full build) less the
/// tensions of the stored kinds ([`Detector::stored`]) that involve one of `blocks`, in both
/// parts, plus what each stored detector finds around them in each scope. The canon part stays
/// shared when no all-canon tension of a stored kind involves those blocks, before or after.
/// Its cost follows the records on those blocks, not the size of the set.
fn verdict_carry(
    st: &ReadState,
    prev: &TensionSet,
    blocks: &[BlockId],
) -> Result<Option<TensionSet>, RdyError> {
    if let Some(e) = &st.error {
        return Err(e.clone());
    }
    if !built_from(&prev.writes, &*st.inflight_set()?) {
        return Ok(None);
    }
    let stored: Vec<&dyn Detector> = st
        .detectors
        .iter()
        .copied()
        .filter(|d| d.stored())
        .collect();
    let mut next = prev.clone();
    if stored.is_empty() {
        return Ok(Some(next));
    }
    // a pair of two cited sides names no block (its tension has no local block to start from),
    // so the delta names none: the next read builds in full
    if blocks.is_empty() {
        return Ok(None);
    }
    let kinds: BTreeSet<_> = stored.iter().map(|d| d.kind()).collect();
    let seeds: BTreeSet<BlockId> = blocks.iter().cloned().collect();
    let of_stored = |t: Option<&Arc<Tension>>| t.is_some_and(|t| kinds.contains(&t.kind));
    let mut canon_gone = BTreeSet::new();
    for b in &seeds {
        for id in prev.by_block.get(b).into_iter().flatten() {
            if of_stored(prev.tensions.get(id)) {
                next.remove(id);
            }
        }
        for id in prev.canon.by_block.get(b).into_iter().flatten() {
            if of_stored(prev.canon.tensions.get(id)) {
                canon_gone.insert(*id);
            }
        }
    }
    let index = canon_index_of(st)?;
    let cx = DetectCx::new(st, &prev.writes, Arc::clone(&index), DetectScope::Inflight);
    let empty = Writes::empty();
    let canon_cx = DetectCx::new(st, &empty, index, DetectScope::Canon);
    let mut canon_found = vec![];
    for d in &stored {
        for t in detect_kept(st, &cx, *d, Some(&seeds))? {
            next.insert(t);
        }
        canon_found.extend(detect_kept(st, &canon_cx, *d, Some(&seeds))?);
    }
    if !canon_gone.is_empty() || !canon_found.is_empty() {
        next.canon = Arc::new(prev.canon.without(&canon_gone).with(canon_found));
    }
    Ok(Some(next))
}

/// The canon part for the detectors of `detectors` that are not stored (each run in the canon
/// scope, always a full run), kept when every side is canon, by id (a repeated id keeps the
/// first). What canon's memo holds: a stored kind's all-canon tensions follow its records, not
/// canon, so [`stored_canon`] gives them per build.
fn canon_part(st: &ReadState, detectors: &[&dyn Detector]) -> Result<CanonPart, RdyError> {
    CANON_RUNS.with(|c| c.set(c.get() + 1));
    let writes = Writes::empty();
    let cx = DetectCx::new(st, &writes, canon_index_of(st)?, DetectScope::Canon);
    let mut out = vec![];
    for d in detectors.iter().filter(|d| !d.stored()) {
        out.extend(detect_kept(st, &cx, *d, None)?);
    }
    Ok(CanonPart {
        shingles: cx.canon_shingles_if_built(),
        ..CanonPart::of(out)
    })
}

/// The all-canon tensions of the stored detectors of `detectors` (D-VA8DA: a semantic tension
/// stays open in canon), each run in the canon scope; none, at no cost, when no such detector
/// has a record.
fn stored_canon(
    st: &ReadState,
    detectors: &[&dyn Detector],
) -> Result<Vec<Arc<Tension>>, RdyError> {
    let mut stored = detectors.iter().filter(|d| d.stored()).peekable();
    if stored.peek().is_none() {
        return Ok(vec![]);
    }
    let writes = Writes::empty();
    let cx = DetectCx::new(st, &writes, canon_index_of(st)?, DetectScope::Canon);
    let mut out = vec![];
    for d in stored {
        out.extend(detect_kept(st, &cx, *d, None)?);
    }
    Ok(out)
}

/// The canon part of `st`'s set after a landing whose blocks (and their decisions' targets) are
/// `seeds`, carried from `prev` (the state before's canon part): canon's memo, filled by the
/// carry when nothing built it yet, joined with the stored kinds' all-canon tensions as
/// [`canon_of`] joins them. A kind whose canon form runs around seeds
/// ([`Detector::canon_seeded`]) drops its tensions on a seed, on its reach and on every block
/// of a tension it drops, and re-detects around all of them; every other kind runs in full.
fn canon_of_landing(
    st: &ReadState,
    prev: &CanonPart,
    seeds: &BTreeSet<BlockId>,
) -> Result<Arc<CanonPart>, RdyError> {
    let built = st.built(&crate::Scope::Canon)?;
    let part = built
        .tension_canon
        .get_or_init(|| canon_carry(st, prev, seeds).map(Arc::new))
        .clone()?;
    let mut stored = stored_canon(st, st.detectors)?;
    stored.extend(super::foreign::canon_tensions(st, st.detectors)?);
    Ok(if stored.is_empty() {
        part
    } else {
        Arc::new(part.with(stored))
    })
}

/// The non-stored canon part of `st` carried from `prev` across a landing on `seeds` (see
/// [`canon_of_landing`]).
fn canon_carry(
    st: &ReadState,
    prev: &CanonPart,
    seeds: &BTreeSet<BlockId>,
) -> Result<CanonPart, RdyError> {
    let writes = Writes::empty();
    let cx = DetectCx::new(st, &writes, canon_index_of(st)?, DetectScope::Canon);
    // canon's shingle index: the one before, with the seeds' entries read again
    if let Some(ix) = &prev.shingles {
        super::drift::carry_shingles(&cx, ix, seeds)?;
    }
    // the stored kinds' all-canon tensions follow their records, not canon: they are joined
    // per build, never carried in the memo
    let stored: BTreeSet<_> = st
        .detectors
        .iter()
        .filter(|d| d.stored())
        .map(|d| d.kind())
        .collect();
    // so do the tensions across projects, which follow the foreign state (repo links, D-Y49PX)
    let mut gone: BTreeSet<Hash> = prev
        .tensions
        .values()
        .filter(|t| stored.contains(&t.kind) || t.has_foreign())
        .map(|t| t.id)
        .collect();
    let mut found = vec![];
    for d in st.detectors.iter().filter(|d| !d.stored()) {
        let of_kind = |id: &Hash| prev.tensions.get(id).is_some_and(|t| t.kind == d.kind());
        if !d.canon_seeded() {
            gone.extend(
                prev.tensions
                    .values()
                    .filter(|t| t.kind == d.kind())
                    .map(|t| t.id),
            );
            found.extend(detect_kept(st, &cx, *d, None)?);
            continue;
        }
        let mut around = seeds.clone();
        around.extend(d.reach(&cx, seeds)?);
        let mut dropped: BTreeSet<BlockId> = BTreeSet::new();
        for b in &around {
            for id in prev.by_block.get(b).into_iter().flatten() {
                if of_kind(id) && gone.insert(*id) {
                    dropped.extend(prev.tensions[id].blocks());
                }
            }
        }
        around.extend(dropped);
        found.extend(detect_kept(st, &cx, *d, Some(&around))?);
    }
    Ok(CanonPart {
        shingles: cx.canon_shingles_if_built(),
        ..prev.without(&gone).with(found)
    })
}

/// The canon part of a state's set for `detectors`: canon's memo when `memo` (shared, not
/// copied), joined with the stored kinds' all-canon tensions when there are any.
fn canon_of(
    st: &ReadState,
    detectors: &[&dyn Detector],
    memo: bool,
) -> Result<Arc<CanonPart>, RdyError> {
    let canon = if memo {
        let built = st.built(&crate::Scope::Canon)?;
        built
            .tension_canon
            .get_or_init(|| canon_part(st, detectors).map(Arc::new))
            .clone()?
    } else {
        Arc::new(canon_part(st, detectors)?)
    };
    let mut stored = stored_canon(st, detectors)?;
    stored.extend(super::foreign::canon_tensions(st, detectors)?);
    Ok(if stored.is_empty() {
        canon
    } else {
        Arc::new(canon.with(stored))
    })
}

/// The full build for `detectors`: the canon part (canon's memo when `memo`, shared, not
/// copied, joined with the stored kinds' all-canon tensions when there are any) and the
/// in-flight part.
fn build(st: &ReadState, detectors: &[&dyn Detector], memo: bool) -> Result<TensionSet, RdyError> {
    if let Some(e) = &st.error {
        return Err(e.clone());
    }
    let canon = canon_of(st, detectors, memo)?;
    let set = st.inflight_set()?;
    let writes = Arc::new(Writes::build(st, &set)?);
    let cx = DetectCx::new(st, &writes, canon_index_of(st)?, DetectScope::Inflight);
    let mut inflight = vec![];
    for d in detectors {
        inflight.extend(detect_kept(st, &cx, *d, None)?);
    }
    Ok(TensionSet::of(canon, inflight, writes))
}

impl ReadState {
    /// tgat1 (the gate judges what lands): the tensions around what landing `changes` (one
    /// version's changes, proposed from view `view`) would write. The state's detectors run
    /// seeded with the blocks the changes write (and the targets their decisions supersede or
    /// revoke), in the in-flight scope, over a context whose in-flight writes are exactly these
    /// changes, as one view (`view`) merges them, and whose in-flight state is the canon their
    /// landing would give; canon is as is. Each tension involves a seed and has a change side; a
    /// change in flight elsewhere, or a later change of the view, is not a side. By id. The cost
    /// follows the proposal, not the in-flight set.
    pub fn landing_tensions(
        &self,
        view: &str,
        changes: &[Hash],
    ) -> Result<Vec<Arc<Tension>>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let reader = self.reader();
        let read: Vec<Change> = changes
            .iter()
            .map(|c| reader.change(c))
            .collect::<Result<_, _>>()?;
        let applied = self.landing_order(&read);
        self.landing_tensions_applied(view, changes, &read, &applied)
    }

    /// [`ReadState::landing_tensions`] of `changes` on the canon `canon_at` (a version's
    /// recorded canon, D-ME2HD): the ops in the order their merge onto that canon applies them,
    /// over canon as of it, so a landing since does not change them. On canon's head, the same
    /// as `landing_tensions`; with no recorded canon (`None`) on a canon that has moved since,
    /// canon as it is.
    pub(crate) fn landing_tensions_at(
        &self,
        view: &str,
        changes: &[Hash],
        canon_at: Option<Hash>,
    ) -> Result<Vec<Arc<Tension>>, RdyError> {
        let Some(at) = canon_at.filter(|h| Some(*h) != self.canon_head()) else {
            return self.landing_tensions(view, changes);
        };
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let reader = self.reader();
        let read: Vec<Change> = changes
            .iter()
            .map(|c| reader.change(c))
            .collect::<Result<_, _>>()?;
        // the merge's order onto that canon, or the list order when it refuses (as on canon)
        let applied: Vec<usize> = reader
            .state_of(Some(at))
            .and_then(|base| reader.merge_onto(Some(at), &base, &read))
            .ok()
            .filter(|merged| merged.conflicts.is_empty())
            .map_or_else(
                || (0..read.len()).collect(),
                |merged| {
                    merged
                        .order
                        .iter()
                        .filter_map(|h| read.iter().position(|c| c.id() == *h))
                        .collect()
                },
            );
        self.landing_detect_in(
            view,
            changes,
            &read,
            &applied,
            self.detectors,
            &Scope::At(at),
        )
    }

    /// FW-JU1 in a view listing: the tensions of the kinds judged on the net change
    /// ([`super::judged_on_the_net_change`]) in their landing form over every change view `view`
    /// includes, which is what proposing the whole view lists: without the changes that read
    /// landed only through a replay (`without_replayed`). By id; none for a view with no other
    /// changes. A listing scoped to the view shows these in place of the in-flight forms of
    /// those kinds, so it never shows another view's unjustified change that the view's own
    /// proposal does not judge.
    pub fn view_net_tensions(&self, view: &str) -> Result<Vec<Arc<Tension>>, RdyError> {
        let (changes, _) = crate::gate::without_replayed(self, &self.included(view))?;
        if changes.is_empty() {
            return Ok(vec![]);
        }
        Ok(self
            .landing_tensions(view, &changes)?
            .into_iter()
            .filter(|t| super::judged_on_the_net_change(t.kind))
            .collect())
    }

    /// The order the landing of `read` applies its changes in: the merge's onto canon, or the
    /// list order when the merge refuses (the gate reports that refusal itself). The merge's
    /// order is memoised on the state by the changes' ids; a refusal is not.
    pub(crate) fn landing_order(&self, read: &[Change]) -> Vec<usize> {
        let ids: Vec<Hash> = read.iter().map(Change::id).collect();
        if let Some(at) = self.memo.order.get(&ids) {
            return at.to_vec();
        }
        match self
            .merge_checked_on_canon(read)
            .and_then(|merged| Ok(merged?))
        {
            Ok((_, at)) => {
                self.memo.order.put(ids, Arc::new(at.clone()));
                at
            }
            Err(_) => (0..read.len()).collect(),
        }
    }

    /// The landing form ([`ReadState::landing_tensions`]) of the stored kinds' tensions
    /// ([`Detector::stored`]) only: what the gate judges of the semantic tensions, at the cost of
    /// the records on the proposal's blocks (final ruling 2).
    pub(crate) fn landing_stored_tensions(
        &self,
        view: &str,
        changes: &[Hash],
    ) -> Result<Vec<Arc<Tension>>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let stored: Vec<&dyn Detector> = self
            .detectors
            .iter()
            .copied()
            .filter(|d| d.stored())
            .collect();
        if stored.is_empty() {
            return Ok(vec![]);
        }
        let reader = self.reader();
        let read: Vec<Change> = changes
            .iter()
            .map(|c| reader.change(c))
            .collect::<Result<_, _>>()?;
        let applied = self.landing_order(&read);
        self.landing_detect(view, changes, &read, &applied, &stored)
    }

    /// [`ReadState::landing_tensions`] for `changes`, read (`read`) and applied in the order
    /// `applied` ([`ReadState::landing_order`]).
    pub(crate) fn landing_tensions_applied(
        &self,
        view: &str,
        changes: &[Hash],
        read: &[Change],
        applied: &[usize],
    ) -> Result<Vec<Arc<Tension>>, RdyError> {
        self.landing_detect(view, changes, read, applied, self.detectors)
    }

    /// The landing run of `detectors` (see [`ReadState::landing_tensions_applied`]).
    fn landing_detect(
        &self,
        view: &str,
        changes: &[Hash],
        read: &[Change],
        applied: &[usize],
        detectors: &[&dyn Detector],
    ) -> Result<Vec<Arc<Tension>>, RdyError> {
        self.landing_detect_in(view, changes, read, applied, detectors, &Scope::Canon)
    }

    /// [`ReadState::landing_detect`] onto the canon `canon` reads (canon, or canon as of a
    /// landing): that canon is the run's canon throughout. A run of the state's own detectors
    /// is memoised on the state, keyed by every other input ([`LandingKey`]); a publish that
    /// moves none of the state's inputs keeps the memo's entries
    /// ([`crate::read_state::memo::LandingInputs`]).
    fn landing_detect_in(
        &self,
        view: &str,
        changes: &[Hash],
        read: &[Change],
        applied: &[usize],
        detectors: &[&dyn Detector],
        canon: &Scope,
    ) -> Result<Vec<Arc<Tension>>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let own = std::ptr::addr_eq(detectors.as_ptr(), self.detectors.as_ptr())
            && detectors.len() == self.detectors.len();
        if !own {
            return self.landing_run(view, changes, read, applied, detectors, canon);
        }
        let key = LandingKey {
            view: view.to_string(),
            changes: changes.to_vec(),
            read: read.iter().map(Change::id).collect(),
            applied: applied.to_vec(),
            canon: canon.clone(),
        };
        let found = self.memo.landing.get_or_try(key, || {
            self.landing_run(view, changes, read, applied, detectors, canon)
                .map(Arc::new)
        })?;
        Ok(found.to_vec())
    }

    /// The body of [`ReadState::landing_detect_in`]: one run of `detectors`.
    fn landing_run(
        &self,
        view: &str,
        changes: &[Hash],
        read: &[Change],
        applied: &[usize],
        detectors: &[&dyn Detector],
        canon: &Scope,
    ) -> Result<Vec<Arc<Tension>>, RdyError> {
        LANDING_DETECTIONS.with(|n| n.set(n.get() + 1));
        self.with_landing_cx(view, changes, read, applied, canon, false, |cx, seeds| {
            let mut out = BTreeMap::new();
            for d in detectors {
                for t in detect_kept(self, cx, *d, Some(seeds))? {
                    out.entry(t.id).or_insert(t);
                }
            }
            Ok(out.into_values().collect())
        })
    }

    /// Calls `f` with the context of a landing's run of `changes` (read as `read`, applied in
    /// the order `applied`, proposed from `view`) onto the canon `canon`, and the run's seeds:
    /// the blocks the changes write and the targets their decisions supersede or revoke. With
    /// `canon_groups`, the context is a candidate's ([`DetectCx::with_canon_groups`]).
    #[allow(clippy::too_many_arguments)]
    fn with_landing_cx<R>(
        &self,
        view: &str,
        changes: &[Hash],
        read: &[Change],
        applied: &[usize],
        canon: &Scope,
        canon_groups: bool,
        f: impl FnOnce(&DetectCx<'_>, &BTreeSet<BlockId>) -> Result<R, RdyError>,
    ) -> Result<R, RdyError> {
        // the canon the landing would give: the ops in the order the merge applies the changes
        let ops = applied_ops(read, applied);
        let canon_m = self.materialized(canon)?;
        let m = canon_m.with(&ops);
        let touched: BTreeSet<&BlockId> = ops.iter().map(Op::block_id).collect();
        let g = self.graph(canon)?.with_changes(
            touched.iter().filter_map(|b| canon_m.get(b)),
            touched.iter().filter_map(|b| m.get(b)),
        );
        let set = InflightSet {
            changes: changes.to_vec(),
            views_of: changes
                .iter()
                .map(|c| (*c, vec![view.to_string()]))
                .collect(),
        };
        let writes = Writes::build(self, &set)?;
        let mut seeds = BTreeSet::new();
        for c in read {
            seeds_into(self, c, &mut seeds)?;
        }
        let mut cx = DetectCx::landing(
            self,
            &writes,
            canon_index_in(self, canon)?,
            canon.clone(),
            Arc::new(m),
            Arc::new(g),
            touched.into_iter().cloned().collect(),
        );
        if canon_groups {
            cx = cx.with_canon_groups();
        }
        f(&cx, &seeds)
    }

    /// Review fix L6/I7 (D-JQD5X, review I1): the open tensions of the canon that landing
    /// `changes` (one version's changes, proposed from view `view`) would give, what a pack
    /// rule's `tension` reads at propose. Every all-canon tension that canon would hold, and
    /// every tension of the landing form, as the canon part's landing carry
    /// ([`canon_of_landing`]) judges them, in the landing's run:
    /// - a kind whose canon form runs around seeds ([`Detector::canon_seeded`]) drops its canon
    ///   tensions on a seed, on its reach and on every block of a tension it drops, and
    ///   re-detects around all of them over the landing's canon, keeping a group of canon
    ///   blocks only: a group that loses a member keeps the rest;
    /// - every other kind runs its canon form in full over the canon the landing would give
    ///   ([`DetectCx::landed`]), as the carry runs it over the canon after the landing (stored
    ///   kinds: as [`stored_canon`] joins them). So a canon condition on a block the version
    ///   edits stays when the edit keeps it and goes when the edit ends it. It adds its landing
    ///   form ([`ReadState::landing_tensions`]).
    ///
    /// Dismissed tensions are left out; by id. The version's own tension list (its readiness
    /// item) is not this set: it stays its landing form and the in-flight forms of its changes.
    pub(crate) fn candidate_tensions(
        &self,
        view: &str,
        changes: &[Hash],
    ) -> Result<Vec<Arc<Tension>>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let reader = self.reader();
        let read: Vec<Change> = changes
            .iter()
            .map(|c| reader.change(c))
            .collect::<Result<_, _>>()?;
        let applied = self.landing_order(&read);
        let canon = self.canon_tensions()?;
        let empty = Writes::empty();
        let canon_cx = DetectCx::new(self, &empty, canon_index_of(self)?, DetectScope::Canon);
        self.with_landing_cx(
            view,
            changes,
            &read,
            &applied,
            &Scope::Canon,
            true,
            |cx, seeds| {
                let landed = cx.landed(&empty);
                let mut out: BTreeMap<Hash, Arc<Tension>> = BTreeMap::new();
                for d in self.detectors {
                    if d.canon_seeded() {
                        let mut around = seeds.clone();
                        around.extend(d.reach(cx, seeds)?);
                        around.extend(d.reach(&canon_cx, seeds)?);
                        let mut dropped: BTreeSet<BlockId> = BTreeSet::new();
                        for t in canon.iter().filter(|t| t.kind == d.kind()) {
                            let blocks = t.blocks();
                            if blocks.iter().any(|b| around.contains(b)) {
                                dropped.extend(blocks);
                            } else {
                                out.entry(t.id).or_insert_with(|| Arc::clone(t));
                            }
                        }
                        around.extend(dropped);
                        for t in detect_candidate(self, cx, *d, &around)? {
                            out.entry(t.id).or_insert(t);
                        }
                    } else {
                        for t in detect_kept(self, &landed, *d, None)? {
                            out.entry(t.id).or_insert(t);
                        }
                        for t in detect_kept(self, cx, *d, Some(seeds))? {
                            out.entry(t.id).or_insert(t);
                        }
                    }
                }
                Ok(out
                    .into_values()
                    .filter(|t| self.tension_status(t) == TensionStatus::Open)
                    .collect())
            },
        )
    }

    /// The event-derived tensions of this state (the state's detectors over canon and every
    /// in-flight change), built on first read.
    pub fn tensions(&self) -> Result<Arc<TensionSet>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let cell = &self.tensions;
        cell.set
            .get_or_init(|| {
                // a carry that cannot run (another in-flight set) or fails falls back to a build
                if let Some((set, around)) = cell.carried(self) {
                    if let Some(around) = around {
                        let _ = cell.around.set(around);
                    }
                    let _ = cell.carried.set(true);
                    return Ok(Arc::new(set));
                }
                let _ = cell.carried.set(false);
                count_full_build();
                build(self, self.detectors, true).map(Arc::new)
            })
            .clone()
    }

    /// The tensions of this state whose every side is canon, by id: what
    /// [`tensions`](Self::tensions)`()?.iter()` lists with every side canon (an in-flight tension
    /// always has a change side, so these are exactly the set's canon part). Read from the set
    /// when it is built; otherwise canon's memo (the one a full build fills and shares) joined
    /// with the stored kinds' all-canon tensions. Never builds the in-flight part.
    pub fn canon_tensions(&self) -> Result<Vec<Arc<Tension>>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let part = match self.tensions.set.get() {
            Some(r) => Arc::clone(&r.clone()?.canon),
            None => canon_of(self, self.detectors, true)?,
        };
        Ok(part.tensions.values().cloned().collect())
    }

    /// The state's tension set when it is built, or when its carry runs (the cost follows the
    /// committed change); `None` when only a full build would give it. Never builds the whole
    /// set: a carry that cannot run leaves the cell unbuilt.
    pub(crate) fn tensions_without_build(&self) -> Option<Arc<TensionSet>> {
        if self.error.is_some() {
            return None;
        }
        let cell = &self.tensions;
        if let Some(r) = cell.set.get() {
            return r.as_ref().ok().cloned();
        }
        let (set, around) = cell.carried(self)?;
        // another reader may have built the cell meanwhile: its set is the same
        cell.set
            .get_or_init(|| {
                if let Some(around) = around {
                    let _ = cell.around.set(around);
                }
                let _ = cell.carried.set(true);
                Ok(Arc::new(set))
            })
            .as_ref()
            .ok()
            .cloned()
    }

    /// The in-flight tensions with one of `changes` as a side, by id: what
    /// `tensions()?.involving_change(c)` gives for each, once. Read from the set when it is
    /// built or carried; otherwise the state's detectors run seeded with the blocks the changes
    /// write (and the targets their decisions supersede or revoke) and each detector's reach,
    /// over every in-flight write, as a carry re-detects around them. Every tension with a
    /// change side involves a block that change writes, so the seeded run finds them all. It
    /// never builds the whole set, and never the canon part (a canon tension has no change
    /// side).
    pub fn tensions_of_changes(&self, changes: &[Hash]) -> Result<Vec<Arc<Tension>>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        match self.tensions_without_build() {
            Some(set) => {
                let mut out: BTreeMap<Hash, Arc<Tension>> = BTreeMap::new();
                for c in changes {
                    for t in set.involving_change(c) {
                        out.entry(t.id).or_insert(t);
                    }
                }
                Ok(out.into_values().collect())
            }
            None => self.tensions_of_changes_seeded(changes),
        }
    }

    /// Test hook: `tensions_of_changes` by the seeded run, whatever the cell holds.
    #[doc(hidden)]
    pub fn tensions_of_changes_seeded(
        &self,
        changes: &[Hash],
    ) -> Result<Vec<Arc<Tension>>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let reader = self.reader();
        let mut seeds = BTreeSet::new();
        for c in changes {
            seeds_into(self, &reader.change(c)?, &mut seeds)?;
        }
        let wanted: BTreeSet<&Hash> = changes.iter().collect();
        let writes = Writes::build(self, &*self.inflight_set()?)?;
        let cx = DetectCx::new(self, &writes, canon_index_of(self)?, DetectScope::Inflight);
        let mut out: BTreeMap<Hash, Arc<Tension>> = BTreeMap::new();
        for d in self.detectors {
            let mut around = seeds.clone();
            around.extend(d.reach(&cx, &seeds)?);
            for t in detect_kept(self, &cx, *d, Some(&around))?
                .into_iter()
                .filter(|t| {
                    t.sides
                        .iter()
                        .any(|s| matches!(s, SideRef::Change(c) if wanted.contains(c)))
                })
            {
                out.entry(t.id).or_insert(t);
            }
        }
        Ok(out.into_values().collect())
    }

    /// Test hook: the tension set `d` finds in this state, built fresh.
    #[doc(hidden)]
    pub fn tensions_with(&self, d: &[&dyn Detector]) -> Result<TensionSet, RdyError> {
        build(self, d, false)
    }

    /// Test hook: the state's tension set built fresh (nothing memoised is read).
    #[doc(hidden)]
    pub fn tensions_rebuilt(&self) -> Result<TensionSet, RdyError> {
        build(self, self.detectors, false)
    }

    /// Test hook: the canon part of the state's tension set, built fresh.
    #[doc(hidden)]
    pub fn canon_tensions_rebuilt(&self) -> Result<Vec<Arc<Tension>>, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let part = canon_part(self, self.detectors)?;
        let part = part.with(stored_canon(self, self.detectors)?);
        Ok(part.tensions.into_iter().map(|(_, t)| t).collect())
    }

    /// Every block involved in an open tension: the event-derived set (all-canon tensions
    /// included) and the read-time area overlaps at `now_ms`, leaving out the dismissed.
    pub fn open_tension_blocks(&self, now_ms: i64) -> Result<BTreeSet<BlockId>, RdyError> {
        let mut out = BTreeSet::new();
        for t in self.tensions()?.iter() {
            if self.tension_status(t) == TensionStatus::Open {
                out.extend(t.blocks());
            }
        }
        for t in self.intent_tensions(now_ms)? {
            if self.tension_status(&t) == TensionStatus::Open {
                out.extend(t.blocks());
            }
        }
        Ok(out)
    }

    /// Test hook: whether this state's tension set is built. Never builds.
    #[doc(hidden)]
    pub fn tensions_built(&self) -> bool {
        self.tensions.set.get().is_some()
    }

    /// Whether this state's tension set was carried from exactly `prev` across `change` (and
    /// nothing else). Never builds.
    pub(crate) fn tensions_carried_from(&self, prev: &Arc<TensionSet>, change: &Hash) -> bool {
        self.tensions_carried() == Some(true)
            && matches!(&self.tensions.carry, Some((p, c, _)) if Arc::ptr_eq(p, prev) && c == change)
    }

    /// Test hook: whether this state's tension set was carried from the state before (`None`
    /// while unbuilt).
    #[doc(hidden)]
    pub fn tensions_carried(&self) -> Option<bool> {
        self.tensions
            .set
            .get()
            .map(|_| self.tensions.carried.get().copied().unwrap_or(false))
    }
}

/// Tests only: what a state retains, by owner, counted apart (task accounting of retained
/// memory across landings). Views are counted by their ref's state (open or closed). Bytes are
/// upper bounds on allocation from [`alloc_model`]: the views map's nodes apart from each
/// entry's own payload ([`view_entry_bytes`]), and the plan heads' map with its keys
/// ([`plan_heads_bytes`]); a shared allocation (an included list, a touched memo) is counted
/// once, with the first entry that holds it.
#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedOwners {
    pub open_views: usize,
    pub closed_views: usize,
    /// Open and closed views whose entry holds a build.
    pub built_open: usize,
    pub built_closed: usize,
    /// Change ids the open and closed entries include, each list once.
    pub open_included: usize,
    pub closed_included: usize,
    /// Block ids the open and closed entries' touched memos hold, each memo once.
    pub open_touched: usize,
    pub closed_touched: usize,
    /// Entries whose build cell holds an error (its payload is in the entry's bytes).
    pub error_cells: usize,
    /// The payload bytes the open and closed entries own beside their builds and the map's
    /// nodes: the map key, the entry's allocation, its name, its head's owner, its included
    /// list, its touched memo and an error cell's payload.
    pub open_view_bytes: usize,
    pub closed_view_bytes: usize,
    /// The views map's nodes ([`alloc_model::hash_map`] over every entry, open or closed).
    pub views_map_bytes: usize,
    pub plan_heads: usize,
    /// The plan heads' map: its nodes and its keys ([`plan_heads_bytes`]).
    pub plan_head_bytes: usize,
    /// The entries of the state's landing-read memos (each at most `READ_MEMO_SLOTS`).
    pub memo_entries: usize,
    /// The as-of and proposal-version entries the states share (each at most
    /// `AS_OF_CACHE_ENTRIES`).
    pub as_of_entries: usize,
    /// The labels the state's coverage memo may carry from (each an older state's inputs,
    /// at most `MEMO_SCOPES`).
    pub coverage_carried: usize,
    /// The drift text cache the state's tension set holds (built sets only).
    pub drift: Option<super::drift::CacheStats>,
    /// The entries of the store's landing snapshot map cache and the bytes it charges against
    /// its budget (`rdy_store::snapshot::MAP_CACHE_BYTES`).
    pub store_map_entries: usize,
    pub store_map_bytes: usize,
    /// The blocks of canon's shingle index the set's canon part holds.
    pub canon_shingle_blocks: Option<usize>,
}

impl RetainedOwners {
    /// The metadata bytes the model bounds: both kinds of entry, the views map and the plan
    /// heads.
    pub fn metadata_bytes(&self) -> usize {
        self.open_view_bytes + self.closed_view_bytes + self.views_map_bytes + self.plan_head_bytes
    }
}

/// Upper bounds on the bytes the collections of the retained-owner accounting allocate, from
/// the structure each crate gives them. A collection's nodes are bounded here; what its
/// entries own beyond their inline size is counted by the caller. `tests/scope_share_alloc.rs`
/// checks each bound against the allocator at the sizes the workloads reach.
#[doc(hidden)]
pub mod alloc_model {
    use std::mem::size_of;

    const WORD: usize = size_of::<usize>();
    /// An `Arc`'s two counts, before its value.
    pub const ARC: usize = 2 * WORD;

    /// imbl's `OrdMap`, a B+tree of nodes of 16: leaves hold the entries; branches hold copies
    /// of up to 16 keys and up to 17 children; every node but the root holds at least 7. So
    /// for `n` entries one leaf when `n <= 16`, else at most `ceil(n / 7)`, and at most
    /// `1 + ceil(leaves / 7)` branches. `key` is `size_of::<K>()`, `entry` is
    /// `size_of::<(K, V)>()` and `key_heap` the most heap one key owns (a branch's copies).
    pub fn ord_map(n: usize, key: usize, entry: usize, key_heap: usize) -> usize {
        if n == 0 {
            return 0;
        }
        let leaf = ARC + 2 * WORD + 16 * entry;
        let branch =
            ARC + (2 * WORD + 16 * key) + (2 * WORD + 17 * WORD) + 2 * WORD + 16 * key_heap;
        let leaves = if n <= 16 { 1 } else { n.div_ceil(7) };
        let branches = if leaves == 1 {
            0
        } else {
            1 + leaves.div_ceil(7)
        };
        leaves * leaf + branches * branch
    }

    /// imbl's `HashMap`, a hash trie of 32 slots a level over 32-bit hashes: the root, a node of
    /// 32 slots; flat leaves of 16 or 32 entries, each made for a slot that holds two entries
    /// or more (so at most `n / 2`, and at most `n / 17` of 32), and inner nodes of 32 slots,
    /// each made when a leaf passes 32 entries (so at most `n / 33` on each of the 6 levels
    /// below the root). `entry` is `size_of::<(K, V)>()`. The bound holds for a map that only
    /// inserts and replaces, as the views map does (a view's ref is never deleted).
    pub fn hash_map(n: usize, entry: usize) -> usize {
        if n == 0 {
            return 0;
        }
        // an entry with its 32-bit hash, aligned; a slot of the inner node is no larger
        let slot = (entry + 8).next_multiple_of(8);
        // (each node with room for its bitmap and control bytes, and 16 bytes of slack)
        let big = ARC + 32 * slot + 32 + 16 + 16;
        let small = ARC + 16 * slot + 16 + 16 + 16;
        big + (n / 2) * small + (n / 17) * big + 6 * (n / 33) * big
    }

    /// std's `BTreeMap` (and `BTreeSet`, whose values take no room): nodes of at most 11
    /// entries, every node but the root holding at least 5. Leaves: one when `n <= 11`, else
    /// at most `ceil(n / 5)`; inner nodes (a leaf with 12 edges) at most `1 + ceil(leaves / 5)`.
    pub fn btree_map(n: usize, key: usize, val: usize) -> usize {
        if n == 0 {
            return 0;
        }
        let leaf = (WORD + 4 + 11 * key + 11 * val).next_multiple_of(WORD);
        let inner = leaf + 12 * WORD;
        let leaves = if n <= 11 { 1 } else { n.div_ceil(5) };
        let inners = if leaves == 1 {
            0
        } else {
            1 + leaves.div_ceil(5)
        };
        leaves * leaf + inners * inner
    }

    /// The heap a JSON value owns: strings at capacity, arrays at capacity, objects as a
    /// `BTreeMap` of their members (with room for an index of them), recursively.
    pub fn json(v: &serde_json::Value) -> usize {
        use serde_json::Value;
        match v {
            Value::String(s) => s.capacity(),
            Value::Array(a) => {
                a.capacity() * size_of::<Value>() + a.iter().map(json).sum::<usize>()
            }
            Value::Object(m) => {
                btree_map(m.len(), size_of::<String>(), size_of::<Value>())
                    + m.len() * 4 * WORD
                    + m.iter().map(|(k, v)| k.capacity() + json(v)).sum::<usize>()
            }
            _ => 0,
        }
    }

    /// The heap an error owns: its message and fix, its issues at capacity with theirs, and
    /// its JSON payloads.
    pub fn error(e: &crate::RdyError) -> usize {
        let issues = e.issues.capacity() * size_of::<rdy_schema::Issue>()
            + e.issues
                .iter()
                .map(|i| {
                    i.message.capacity()
                        + i.fix.capacity()
                        + i.block.as_ref().map_or(0, |b| b.as_str().len())
                })
                .sum::<usize>();
        let warnings = e.warnings.as_ref().map_or(0, |w| {
            size_of::<Vec<serde_json::Value>>()
                + w.capacity() * size_of::<serde_json::Value>()
                + w.iter().map(json).sum::<usize>()
        });
        e.message.capacity()
            + e.fix.capacity()
            + issues
            + e.corrected.as_ref().map_or(0, json)
            + e.briefing.as_ref().map_or(0, json)
            + warnings
    }
}

/// The payload bytes view entry `e`, under map key `key`, owns beside its build and the views
/// map's nodes: the key's heap, the entry's shared allocation, its name, its head's owner, its
/// included list (when `included` is true: the first entry seen with that list) at capacity,
/// its touched memo (when `touched` is true: the first entry seen with it; the set's nodes and
/// each id's text) and an error its build cell holds. A built cell's build (shared with canon,
/// or dropped on close) is counted apart.
pub(crate) fn view_entry_bytes(
    key: &String,
    e: &crate::read_state::Entry,
    included: bool,
    touched: bool,
) -> usize {
    use alloc_model::{ARC, btree_map, error};
    use std::mem::size_of;
    let mut n = key.capacity() + ARC + size_of::<crate::read_state::Entry>();
    n += e.name.as_ref().map_or(0, String::capacity);
    if let Some(o) = e.head.as_ref().and_then(|h| h.owner.as_ref()) {
        n += o.actor.capacity() + o.run.as_ref().map_or(0, String::capacity);
    }
    if included {
        n += ARC + size_of::<Vec<Hash>>() + e.included.capacity() * size_of::<Hash>();
    }
    if touched && let Some(t) = e.touched.get() {
        n += ARC + size_of::<BTreeSet<BlockId>>() + btree_map(t.len(), size_of::<BlockId>(), 0);
        n += t.iter().map(|b| b.as_str().len()).sum::<usize>();
    }
    if let Some(Err(err)) = e.cell.get() {
        n += error(err);
    }
    n
}

/// The bytes the `plan/` heads' map owns: its nodes ([`alloc_model::ord_map`]) and each
/// key's heap.
#[doc(hidden)]
pub fn plan_heads_bytes(map: &OrdMap<String, Hash>) -> usize {
    use std::mem::size_of;
    let key_heap = map.keys().map(String::capacity).max().unwrap_or(0);
    alloc_model::ord_map(
        map.len(),
        size_of::<String>(),
        size_of::<(String, Hash)>(),
        key_heap,
    ) + map.keys().map(String::capacity).sum::<usize>()
}

/// Tests only: a cache a state holds, emptied by [`ReadState::release_cache_for_tests`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheOwner {
    /// The as-of and proposal-version entries (old scopes) the states share.
    AsOf,
    /// The state's landing-read memos (orders, prospective canons and their issues).
    Memo,
    /// The drift text cache of the state's tension set.
    Drift,
    /// The version-position cache the states share.
    Vpos,
    /// The blocks each open proposal version writes, shared by the states.
    ProposalTouched,
    /// The state's coverage memo (the entries it worked out; not those carried from before).
    Coverage,
    /// The older states' coverage inputs the state's coverage memo may carry from (each a
    /// label's structural layer, build, graph and tension set).
    CoverageCarried,
    /// Canon's version steps, kept across canon builds (`history::StepCache`).
    CanonSteps,
    /// The store's cache of landing snapshot maps (`rdy_store::snapshot::MapCache`, within its
    /// byte budget); emptied, its tables keep their capacity.
    StoreMaps,
}

impl ReadState {
    /// Test hook: what this state retains, by owner. Never builds.
    #[doc(hidden)]
    pub fn retained_owners_for_tests(&self) -> RetainedOwners {
        let mut out = RetainedOwners::default();
        let mut lists: std::collections::HashSet<*const Vec<Hash>> =
            std::collections::HashSet::new();
        let mut memos: std::collections::HashSet<*const BTreeSet<BlockId>> =
            std::collections::HashSet::new();
        for (name, e) in self.views.iter() {
            let closed = e.head.as_ref().is_some_and(|h| h.closed);
            let first = lists.insert(Arc::as_ptr(&e.included));
            let touched_first = e
                .touched
                .get()
                .is_some_and(|t| memos.insert(Arc::as_ptr(t)));
            let bytes = view_entry_bytes(name, e, first, touched_first);
            let included = if first { e.included.len() } else { 0 };
            let touched = if touched_first {
                e.touched.get().map_or(0, |t| t.len())
            } else {
                0
            };
            let built = usize::from(e.built_ok().is_some());
            out.error_cells += usize::from(matches!(e.cell.get(), Some(Err(_))));
            if closed {
                out.closed_views += 1;
                out.built_closed += built;
                out.closed_included += included;
                out.closed_touched += touched;
                out.closed_view_bytes += bytes;
            } else {
                out.open_views += 1;
                out.built_open += built;
                out.open_included += included;
                out.open_touched += touched;
                out.open_view_bytes += bytes;
            }
        }
        out.views_map_bytes = alloc_model::hash_map(
            self.views.len(),
            std::mem::size_of::<(String, Arc<crate::read_state::Entry>)>(),
        );
        out.plan_heads = self.plan_heads.len();
        out.plan_head_bytes = plan_heads_bytes(&self.plan_heads);
        out.memo_entries = self.memo.held();
        out.as_of_entries = self.as_of.held();
        out.coverage_carried = self.coverage_memo.carried();
        (out.store_map_entries, out.store_map_bytes) = self.reader().map_cache_stats_for_tests();
        if let Some(Ok(set)) = self.tensions.set.get() {
            out.drift = Some(set.writes.texts().stats());
            out.canon_shingle_blocks = set.canon.shingles.as_ref().map(|ix| ix.len());
        }
        out
    }

    /// Test hook: a deep copy of what [`ReadState::retained_owners_for_tests`] counts as
    /// metadata, built afresh: the views map with each entry's metadata (its name, head,
    /// included list, touched memo and an error cell; no build) and the plan heads. A list or
    /// memo two entries share is copied once and shared by both copies. A test measures the
    /// copy's allocation against the model.
    #[doc(hidden)]
    pub fn metadata_copy_for_tests(&self) -> Box<dyn std::any::Any> {
        use crate::read_state::Entry;
        let mut lists: std::collections::HashMap<*const Vec<Hash>, Arc<Vec<Hash>>> =
            std::collections::HashMap::new();
        let mut memos: std::collections::HashMap<*const BTreeSet<BlockId>, Arc<BTreeSet<BlockId>>> =
            std::collections::HashMap::new();
        let mut views: imbl::HashMap<String, Arc<Entry>> = imbl::HashMap::new();
        for (name, e) in self.views.iter() {
            let included = Arc::clone(
                lists
                    .entry(Arc::as_ptr(&e.included))
                    .or_insert_with(|| Arc::new(e.included.as_ref().clone())),
            );
            let copy = Entry::new(e.name.clone(), e.base, e.head.clone(), included);
            if let Some(t) = e.touched.get() {
                let t = memos
                    .entry(Arc::as_ptr(t))
                    .or_insert_with(|| Arc::new(t.as_ref().clone()));
                let _ = copy.touched.set(Arc::clone(t));
            }
            if let Some(Err(err)) = e.cell.get() {
                let _ = copy.cell.set(Err(err.clone()));
            }
            views.insert(name.clone(), Arc::new(copy));
        }
        let plan_heads: OrdMap<String, Hash> = self
            .plan_heads
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        drop((lists, memos));
        Box::new((views, plan_heads))
    }

    /// Test hook: empties cache `owner` this state holds (and the states that share it hold).
    /// A test reads the bytes that frees as the bytes that cache alone retained. No result
    /// changes: each cache computes again what it no longer holds.
    #[doc(hidden)]
    pub fn release_cache_for_tests(&self, owner: CacheOwner) {
        match owner {
            CacheOwner::AsOf => self.as_of.release(),
            CacheOwner::Memo => self.memo.release(),
            CacheOwner::Drift => {
                if let Some(Ok(set)) = self.tensions.set.get() {
                    set.writes.texts().release();
                }
            }
            CacheOwner::Vpos => {
                *self.vpos.lock().unwrap_or_else(|e| e.into_inner()) =
                    crate::version::VposCache::default();
            }
            CacheOwner::ProposalTouched => self
                .proposal_touched
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear(),
            CacheOwner::Coverage => self.coverage_memo.release(),
            CacheOwner::CoverageCarried => self.coverage_memo.release_carried(),
            CacheOwner::CanonSteps => self.canon_step_cache.clear(),
            CacheOwner::StoreMaps => self.reader().clear_map_cache_for_tests(),
        }
    }

    /// Test hook: the drift text cache this state's tension set holds, when the set is built.
    /// Never builds.
    #[doc(hidden)]
    pub fn drift_cache_stats(&self) -> Option<super::drift::CacheStats> {
        match self.tensions.set.get() {
            Some(Ok(set)) => Some(set.writes.texts().stats()),
            _ => None,
        }
    }
}

/// QA only (`qa-memory-census`): who holds the memory of one open project, owner by owner.
///
/// A walk names every allocation by its address and marks it with each root that reaches it, so
/// an owner's bytes split into those it alone holds (`exclusive`) and those it shares. Byte
/// columns are requested bytes, at the capacity each buffer has. A unit is measured when its
/// size follows from a layout, and estimated when it is worked out from one that cannot be read
/// (`rdy_graph::census`). Only measured bytes are given as the required state or as what a
/// release frees; the estimates stand beside them and no proof subtracts them. The index
/// database's page cache cannot be walked: its row gives the database's own count as
/// unreconciled bytes, which may overlap any other and may count a page twice. The walk reads
/// and never builds, clears or changes anything.
///
/// Not walked, so part of any residual against the allocator: the pack with its rules, the
/// foreign and semantic states' entries, the vector weights, the mention scans' contents, the
/// open log and index handles, and everything outside the engine.
#[cfg(feature = "qa-memory-census")]
pub mod census {
    use super::{CanonPart, TensionSet};
    use crate::read_state::{Built, Entry};
    use crate::{Materialized, Rdy, ReadState, Scope};
    use rdy_graph::Graph;
    use rdy_graph::census::*;
    pub use rdy_graph::census::{Sizing, Visit};
    use rdy_model::{BlockId, Hash, Op};
    use serde::Serialize;
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::mem::size_of;
    use std::panic::Location;
    use std::sync::{Arc, Mutex};

    // ---- the walk

    struct Unit {
        bytes: usize,
        roots: u128,
        model: bool,
    }

    /// The allocations found so far and the root the walk is on.
    #[derive(Default)]
    struct Walk {
        units: HashMap<usize, Unit>,
        bit: u128,
        roots: u32,
    }

    impl Visit for Walk {
        fn unit(&mut self, at: usize, bytes: usize, sizing: Sizing) -> bool {
            let unit = self.units.entry(at).or_insert(Unit {
                bytes,
                roots: 0,
                model: sizing == Sizing::Model,
            });
            let new = unit.roots & self.bit == 0;
            unit.roots |= self.bit;
            new
        }
    }

    impl Walk {
        /// A new root, which the walk is now on.
        fn root(&mut self) -> u128 {
            assert!(self.roots < 128, "more roots than the walk can name");
            self.bit = 1 << self.roots;
            self.roots += 1;
            self.bit
        }

        /// The bytes `roots` reach, those they alone reach, and the modelled ones of those.
        fn of(&self, roots: u128) -> (u64, u64, u64) {
            let (mut inclusive, mut exclusive, mut modelled) = (0, 0, 0);
            for u in self.units.values().filter(|u| u.roots & roots != 0) {
                inclusive += u.bytes as u64;
                if u.roots & !roots == 0 {
                    exclusive += u.bytes as u64;
                    if u.model {
                        modelled += u.bytes as u64;
                    }
                }
            }
            (inclusive, exclusive, modelled)
        }

        /// The bytes reached by `roots` and by none of `but`, and the modelled ones.
        fn only(&self, roots: u128, but: u128) -> (u64, u64) {
            self.units
                .values()
                .filter(|u| u.roots & roots != 0 && u.roots & but == 0)
                .fold((0, 0), |(n, m), u| {
                    let b = u.bytes as u64;
                    (n + b, if u.model { m + b } else { m })
                })
        }
    }

    /// One measured allocation of a report, for a control to check against the allocator:
    /// an address inside it, the bytes claimed, and whether the required state or the capped
    /// caches' reconciled figure counts them.
    #[doc(hidden)]
    #[derive(Clone, Copy, Debug)]
    pub struct MeasuredUnit {
        pub at: usize,
        pub bytes: usize,
        pub required: bool,
        pub capped: bool,
    }

    /// The bytes one walk finds, and how many of them are modelled.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
    pub struct Walked {
        pub bytes: u64,
        pub modelled: u64,
    }

    /// What `walk` finds in the structure it is given, each allocation once.
    pub fn measure<R>(walk: impl FnOnce(&mut dyn Visit) -> R) -> Walked {
        let mut w = Walk::default();
        let all = w.root();
        walk(&mut w);
        let (bytes, modelled) = w.only(all, 0);
        Walked { bytes, modelled }
    }

    /// `n` kept version steps built afresh (the caller holds them), and what a walk finds.
    pub fn steps_probe(n: usize) -> (Box<dyn std::any::Any>, Walked) {
        crate::history::census_steps_probe(n, |walk| measure(|v| walk(v)))
    }

    // ---- who called

    type Caller = (&'static str, &'static str, &'static str, u32);

    static CALLERS: Mutex<BTreeMap<Caller, u64>> = Mutex::new(BTreeMap::new());

    /// Counts a call of `read` of `scope` from `at`, unless it came from `own`, the read's own
    /// module.
    pub(crate) fn caller(
        read: &'static str,
        scope: &Scope,
        at: &'static Location<'static>,
        own: &str,
    ) {
        if at.file() == own {
            return;
        }
        let scope = match scope {
            Scope::Canon => "canon",
            Scope::View(_) => "view",
            Scope::At(_) => "at",
            Scope::Inflight => "inflight",
            Scope::Proposal(_) => "proposal",
        };
        let mut callers = CALLERS.lock().unwrap_or_else(|e| e.into_inner());
        *callers
            .entry((read, scope, at.file(), at.line()))
            .or_default() += 1;
    }

    fn callers() -> BTreeMap<String, u64> {
        CALLERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|((read, scope, file, line), n)| (format!("{read}({scope}) {file}:{line}"), *n))
            .collect()
    }

    // ---- the structures

    fn id(v: &mut dyn Visit, id: &BlockId) {
        text(v, id.as_str());
    }

    fn materialized(v: &mut dyn Visit, m: &Arc<Materialized>) {
        if arc(v, m) {
            m.census(v);
        }
    }

    fn graph(v: &mut dyn Visit, g: &Arc<Graph>) {
        if arc(v, g) {
            g.census(v);
        }
    }

    fn tree(v: &mut dyn Visit, nodes: &Vec<crate::paths::TreeNode>) {
        if !vec_room(v, nodes) {
            return;
        }
        for n in nodes {
            string(v, &n.path);
            string(v, &n.name);
            string(v, &n.id);
            string(v, &n.block_type);
            opt_string(v, &n.title);
            opt_string(v, &n.doc_type);
            opt_string(v, &n.lifecycle);
            tree(v, &n.children);
        }
    }

    fn tension(v: &mut dyn Visit, t: &Arc<crate::tensions::Tension>) {
        if arc(v, t) {
            vec_room(v, &t.sides);
            if vec_room(v, &t.involved) {
                for i in &t.involved {
                    id(v, &i.block);
                }
            }
            string(v, &t.summary);
            if let Some(d) = &t.deviated {
                id(v, d);
            }
        }
    }

    fn by_block(v: &mut dyn Visit, map: &imbl::OrdMap<BlockId, imbl::OrdSet<Hash>>) {
        ord_map(v, map);
        for (block, ids) in map {
            id(v, block);
            ord_set(v, ids);
        }
    }

    fn tensions_by_id(v: &mut dyn Visit, map: &imbl::OrdMap<Hash, Arc<crate::tensions::Tension>>) {
        ord_map(v, map);
        for t in map.values() {
            tension(v, t);
        }
    }

    fn canon_part(v: &mut dyn Visit, part: &Arc<CanonPart>) {
        if arc(v, part) {
            tensions_by_id(v, &part.tensions);
            by_block(v, &part.by_block);
            if let Some(ix) = &part.shingles
                && arc(v, ix)
            {
                ix.census(v);
            }
        }
    }

    fn tension_set(v: &mut dyn Visit, set: &Arc<TensionSet>) {
        if !arc(v, set) {
            return;
        }
        canon_part(v, &set.canon);
        tensions_by_id(v, &set.tensions);
        by_block(v, &set.by_block);
        ord_map(v, &set.by_change);
        for ids in set.by_change.values() {
            ord_set(v, ids);
        }
        if arc(v, &set.writes) {
            set.writes.census(v);
        }
    }

    /// The structures canon's build derives, apart from its materialization.
    fn derived(v: &mut dyn Visit, b: &Built) {
        if arc(v, &b.conflicts) && vec_room(v, &b.conflicts) {
            for c in b.conflicts.iter() {
                id(v, &c.block);
                vec_room(v, &c.sides);
            }
        }
        if let Some(g) = b.graph.get() {
            graph(v, g);
        }
        if let Some(t) = b.tree.get()
            && arc(v, t)
        {
            tree(v, t);
        }
        if let Some(l) = b.lexicon.get()
            && arc(v, l)
        {
            l.census(v);
        }
        if let Some(s) = b.structural.get() {
            crate::coverage::Structural::census(s, v);
        }
        if let Some(ix) = b.tension_index.get()
            && arc(v, ix)
        {
            ix.census(v);
        }
        if let Some(Ok(part)) = b.tension_canon.get() {
            canon_part(v, part);
        }
        if let Some(s) = b.snapshot.get()
            && arc(v, s)
        {
            btree_map(v, &s.blocks);
            for block in s.blocks.keys() {
                id(v, block);
            }
        }
        vec_room(v, &b.mentions.lock().unwrap_or_else(|e| e.into_inner()));
    }

    /// The layer a carried structural layer came from, and the blocks it recomputed.
    fn structural_from(v: &mut dyn Visit, b: &Built) {
        if let Some((from, dirty)) = b.structural_from.get() {
            crate::coverage::Structural::census(from, v);
            if arc(v, dirty) {
                btree_set(v, dirty);
                for block in dirty.iter() {
                    id(v, block);
                }
            }
        }
    }

    fn built(v: &mut dyn Visit, b: &Arc<Built>) {
        if arc(v, b) {
            materialized(v, &b.m);
            derived(v, b);
            structural_from(v, b);
        }
    }

    /// A view or cache entry without its build.
    fn entry_meta(v: &mut dyn Visit, e: &Arc<Entry>) {
        arc(v, e);
        opt_string(v, &e.name);
        if let Some(owner) = e.head.as_ref().and_then(|h| h.owner.as_ref()) {
            string(v, &owner.actor);
            opt_string(v, &owner.run);
        }
        if arc(v, &e.included) {
            vec_room(v, &e.included);
        }
        if let Some(touched) = e.touched.get()
            && arc(v, touched)
        {
            btree_set(v, touched);
            for block in touched.iter() {
                id(v, block);
            }
        }
        if let Some(Err(err)) = e.cell.get() {
            v.unit(
                std::ptr::from_ref(&e.cell) as usize + 6,
                super::alloc_model::error(err),
                Sizing::Model,
            );
        }
    }

    fn entry(v: &mut dyn Visit, e: &Arc<Entry>) {
        entry_meta(v, e);
        if let Some(b) = e.built_ok() {
            built(v, b);
        }
    }

    fn tags(v: &mut dyn Visit, st: &ReadState) {
        if arc(v, &st.tags) && vec_room(v, &st.tags) {
            for (_, tag) in st.tags.iter() {
                string(v, &tag.name);
                opt_string(v, &tag.message);
            }
        }
    }

    fn plan_heads(v: &mut dyn Visit, st: &ReadState) {
        ord_map(v, &st.plan_heads);
        for view in st.plan_heads.keys() {
            string(v, view);
        }
    }

    /// The views map's slots and keys, without the entries.
    fn views_map(v: &mut dyn Visit, st: &ReadState) {
        for (name, _) in &st.views {
            hash_trie_entry::<String, Arc<Entry>>(v, name);
            string(v, name);
        }
    }

    /// The state itself and what it holds beside canon, the views and their caches.
    fn other_state(v: &mut dyn Visit, st: &Arc<ReadState>) {
        arc(v, st);
        let c = &st.coord_heads;
        if arc(v, c) {
            btree_map(v, &c.intents);
            btree_map(v, &c.alt_sets);
            btree_map(v, &c.open_intents);
            btree_map(v, &c.open_alts);
            btree_map(v, &c.alt_members);
            btree_map(v, &c.settled_alts);
            btree_map(v, &c.lost_members);
            btree_map(v, &c.alt_binds);
            for name in c.alt_members.keys().chain(c.lost_members.keys()) {
                string(v, name);
            }
        }
        arc(v, &st.semantic);
        arc(v, &st.foreign);
        arc(v, &st.dismissals);
        ord_map(v, &*st.dismissals);
        arc(v, &st.mention_dismissals);
        ord_map(v, &*st.mention_dismissals);
        arc(v, &st.as_of);
        arc(v, &st.vpos);
        arc(v, &st.proposal_touched);
        arc(v, &st.canon_step_cache);
    }

    fn inflight(v: &mut dyn Visit, st: &ReadState) {
        let cell = &st.inflight_cell;
        if !arc(v, cell) {
            return;
        }
        if let Some(Ok(set)) = cell.set.get()
            && arc(v, set)
        {
            vec_room(v, &set.changes);
            btree_map(v, &set.views_of);
            for names in set.views_of.values() {
                if vec_room(v, names) {
                    for n in names {
                        string(v, n);
                    }
                }
            }
        }
        if let Some(Ok(e)) = cell.entry.get() {
            entry(v, e);
        }
        if let Some(last) = cell.last.get()
            && arc(v, last)
        {
            for (block, _) in last.iter() {
                hash_trie_entry::<BlockId, Hash>(v, block);
                id(v, block);
            }
        }
    }

    /// The set a state's cell holds, when built.
    fn tension_current(v: &mut dyn Visit, st: &ReadState) {
        arc(v, &st.tensions);
        if let Some(Ok(set)) = st.tensions.set.get() {
            tension_set(v, set);
        }
    }

    /// What a state's cell keeps to carry its set from; how many predecessors it holds.
    fn tension_predecessor(v: &mut dyn Visit, st: &ReadState) -> usize {
        let cell = &st.tensions;
        let mut held = 0;
        if let Some((prev, _, view)) = &cell.carry {
            held += 1;
            tension_set(v, prev);
            string(v, view);
        }
        if let Some((prev, blocks)) = &cell.verdict {
            held += 1;
            tension_set(v, prev);
            if vec_room(v, blocks) {
                for b in blocks {
                    id(v, b);
                }
            }
        }
        if let Some(prev) = &cell.views {
            held += 1;
            tension_set(v, prev);
        }
        if let Some(ops) = &cell.landed
            && vec_room(v, ops)
        {
            for op in ops {
                if let Op::Create { block: b } | Op::Update { block: b, .. } = op {
                    block(v, b);
                }
            }
        }
        if let Some(around) = cell.around.get() {
            btree_set(v, around);
            for b in around {
                id(v, b);
            }
        }
        held
    }

    fn read_memos(v: &mut dyn Visit, st: &ReadState) {
        st.memo.census(v, &mut materialized, &mut |v, found| {
            if arc(v, found) && vec_room(v, found) {
                for t in found.iter() {
                    tension(v, t);
                }
            }
        });
    }

    /// Everything a state reaches.
    fn whole_state(v: &mut dyn Visit, st: &Arc<ReadState>) {
        other_state(v, st);
        entry(v, &st.canon);
        views_map(v, st);
        for (_, e) in &st.views {
            entry(v, e);
        }
        plan_heads(v, st);
        tags(v, st);
        inflight(v, st);
        tension_current(v, st);
        tension_predecessor(v, st);
        read_memos(v, st);
        for current in [true, false] {
            st.coverage_memo.census_list(v, current);
        }
        for label in st.coverage_memo.census_labels() {
            if arc(v, &label.memo) {
                label.memo.census(v, &mut |v, m, g, set| {
                    materialized(v, m);
                    graph(v, g);
                    tension_set(v, set);
                });
            }
        }
        st.coverage_memo.census_local(v);
    }

    // ---- the report

    /// One owner.
    #[derive(Clone, Debug, Serialize)]
    pub struct OwnerRow {
        pub branch: &'static str,
        pub owner: String,
        pub allocation_site: &'static str,
        pub root: &'static str,
        pub release: &'static str,
        pub entries: u64,
        /// The owner's bound, in the unit its entries or bytes are capped in.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub cap: Option<u64>,
        pub inclusive_bytes: u64,
        pub shared_bytes: u64,
        pub exclusive_bytes: u64,
        /// Of the exclusive bytes, the modelled ones.
        pub modelled_bytes: u64,
        /// What an owner that cannot be walked counts for itself: it may overlap any other row
        /// and may count a byte twice, so it is no part of the columns above.
        pub unreconciled_bytes: u64,
    }

    /// One label of the coverage memo.
    #[derive(Clone, Debug, Serialize)]
    pub struct CoverageLabel {
        pub label: String,
        /// `current` (this state worked it out) or `previous` (carried).
        pub carry: &'static str,
        /// `canon`, `inflight`, or the view's `active`, `empty`, `closed` or `absent`.
        pub status: &'static str,
        /// A carried entry whose label this state has worked out again.
        pub superseded: bool,
        pub source_seq: String,
        /// Which materialization it was worked out from, by order of appearance.
        pub input: usize,
        /// Measured bytes the entry reaches, and those it alone reaches.
        pub inclusive_bytes: u64,
        pub exclusive_bytes: u64,
        /// The estimate of the other bytes it alone reaches.
        pub estimated_bytes: u64,
    }

    /// What releasing the carried entries nothing reads again would free: those superseded,
    /// those of views with no change (empty, closed or gone), and both together. `freed` bytes
    /// are measured; the estimated ones are apart.
    #[derive(Clone, Copy, Debug, Default, Serialize)]
    pub struct CoverageEdges {
        pub superseded_labels: usize,
        pub superseded_freed_bytes: u64,
        pub superseded_estimated_bytes: u64,
        pub inactive_labels: usize,
        pub inactive_freed_bytes: u64,
        pub inactive_estimated_bytes: u64,
        pub both_freed_bytes: u64,
        pub both_estimated_bytes: u64,
    }

    /// The bytes canon's current state needs: its blocks, the indexes derived from them and the
    /// open refs (the views map, the open views' metadata, the plan heads and the tags). A
    /// shared allocation counts once, in the first of the three that reaches it. These are
    /// measured bytes only, the ones a proof may subtract.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
    pub struct RequiredState {
        pub total: u64,
        pub canon_content_bytes: u64,
        pub canon_derived_bytes: u64,
        pub current_ref_bytes: u64,
        /// The estimates of the same state's other bytes, which no proof subtracts.
        pub estimated: RequiredEstimate,
        /// Measured bytes of this state that a capped cache reaches too: left out above, as net
        /// memory leaves the capped caches out already.
        pub capped_overlap_bytes: u64,
    }

    /// The estimated part of the required state, by the same three components.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
    pub struct RequiredEstimate {
        pub total: u64,
        pub canon_content_bytes: u64,
        pub canon_derived_bytes: u64,
        pub current_ref_bytes: u64,
    }

    /// The capped caches as the closure proof reads them, in place of their own total
    /// (`StoreReader::capped_cache_bytes`), which stays as it is.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
    pub struct CappedCaches {
        /// The measured allocations the map cache reaches, each once. The required state
        /// leaves them out, so a proof takes each off one time.
        pub reconciled_bytes: u64,
        /// What nothing reconciled: the index database's own count of its page cache, and the
        /// rest of the map cache's (the larger of the walk's estimates and what its own count
        /// has beyond the measured bytes). No proof may take it off as if it were known.
        pub unreconciled_bytes: u64,
    }

    /// The identities of the roots, to tell whether anything was replaced between two reports.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize)]
    pub struct Roots {
        pub state: String,
        pub canon_entry: String,
        pub canon_build: String,
    }

    #[derive(Clone, Debug, Default, Serialize)]
    pub struct Counts {
        pub canon_blocks: usize,
        pub pending_proposals: usize,
        pub open_views: usize,
        pub open_empty_views: usize,
        pub open_active_views: usize,
        pub closed_views: usize,
        pub view_builds: usize,
        pub closed_view_builds: usize,
        pub plan_heads: usize,
        pub proposal_lru: usize,
        pub landing_lru: usize,
        pub evicted_entries_alive: usize,
        pub coverage_current: usize,
        pub coverage_previous: usize,
        pub coverage_superseded_carry: usize,
        pub coverage_empty_carry: usize,
        pub coverage_closed_carry: usize,
        pub coverage_absent_carry: usize,
        pub coverage_input_roots: usize,
        pub coverage_local_entries: usize,
        pub brief_records: usize,
        pub brief_entries: usize,
        pub brief_table_capacity: usize,
        pub canon_steps: usize,
        pub canon_step_capacity: usize,
        pub canon_steps_taken: u64,
        pub canon_steps_returned: u64,
        pub vpos_positions: usize,
        pub vpos_tag_marks: usize,
        pub vpos_landing_marks: usize,
        pub proposal_touched_sets: usize,
        pub proposal_touched_ids: usize,
        pub read_memo_entries: usize,
        pub tensions: usize,
        pub tension_predecessors: usize,
        pub inflight_changes: usize,
        pub old_structural_layers: usize,
        pub store_map_entries: usize,
        pub store_map_bytes: usize,
        pub included_set_names: usize,
        pub included_set_hashes: usize,
        pub index_cache_bytes: usize,
        pub drift_entries: usize,
        pub drift_bytes: usize,
        pub weights_built: usize,
        pub mention_scans: usize,
        pub held_readers: usize,
        pub logged_is_current: bool,
        pub clear_calls: u64,
    }

    /// The owners of one project's memory at one published state.
    #[derive(Clone, Debug, Serialize)]
    pub struct MemoryCensus {
        pub seq: String,
        pub canon_head: Option<String>,
        pub roots: Roots,
        pub counts: Counts,
        pub required_state_bytes: RequiredState,
        pub capped_caches: CappedCaches,
        /// The closed views' metadata, which the required state leaves out.
        pub closed_ref_bytes: u64,
        pub owners: Vec<OwnerRow>,
        pub coverage_labels: Vec<CoverageLabel>,
        pub coverage_edges: CoverageEdges,
        /// The proposal versions the proposal cache holds.
        pub proposal_lru: Vec<String>,
        /// The landings the old-landing cache holds.
        pub landing_lru: Vec<String>,
        pub callers: BTreeMap<String, u64>,
        /// Every walked allocation once.
        pub unique_requested_bytes: u64,
        pub modelled_bytes: u64,
        /// What glibc's chunk headers and rounding add to the walked allocations (modelled).
        pub allocator_overhead_bytes: u64,
        /// The live bytes the walk's own bookkeeping held while the report was taken.
        pub scratch_bytes: Option<u64>,
    }

    /// Where a row's numbers come from.
    struct Row {
        branch: &'static str,
        owner: &'static str,
        site: &'static str,
        root: &'static str,
        release: &'static str,
        entries: u64,
        cap: Option<u64>,
        bits: u128,
        unreconciled: u64,
    }

    #[allow(clippy::too_many_arguments)]
    fn row(
        branch: &'static str,
        owner: &'static str,
        site: &'static str,
        root: &'static str,
        release: &'static str,
        entries: usize,
        cap: Option<usize>,
        bits: u128,
    ) -> Row {
        Row {
            branch,
            owner,
            site,
            root,
            release,
            entries: entries as u64,
            cap: cap.map(|c| c as u64),
            bits,
            unreconciled: 0,
        }
    }

    /// A row of an owner that cannot be walked, with its own count.
    fn unreconciled(mut row: Row, bytes: usize) -> Row {
        row.unreconciled = bytes as u64;
        row
    }

    fn seq_text(at: rdy_store::segment::Location) -> String {
        format!("{}:{}", at.segment, at.offset)
    }

    fn address<T>(a: &Arc<T>) -> String {
        format!("{:p}", Arc::as_ptr(a))
    }

    /// The report of `rdy` at its published state; `held` are states a reader still holds, and
    /// `live` reads the allocator's live bytes (`None` where it cannot). `units`, when given,
    /// takes every measured allocation.
    pub(crate) fn take(
        rdy: &Rdy,
        held: &[Arc<ReadState>],
        live: &dyn Fn() -> Option<u64>,
        units: Option<&mut Vec<MeasuredUnit>>,
    ) -> MemoryCensus {
        let before = live();
        let st = rdy.read();
        let reader = st.reader();
        let mut w = Walk::default();
        let mut rows: Vec<Row> = vec![];
        let mut n = Counts::default();
        const STATE: &str = "published read state";

        // B1: canon and the open refs, in the order the required state charges them
        let content = w.root();
        let canon_built = st.canon.built_ok();
        if let Some(b) = canon_built {
            materialized_content(&mut w, &b.m);
            n.canon_blocks = b.m.len();
        }
        rows.push(row(
            "B1",
            "canon_content",
            "materialize.rs: Materialized blocks and versions",
            STATE,
            "replaced by the next landing's build",
            n.canon_blocks,
            None,
            content,
        ));
        let derived_bit = w.root();
        entry_meta(&mut w, &st.canon);
        if let Some(b) = canon_built {
            arc(&mut w, b);
            b.m.census_index(&mut w);
            derived(&mut w, b);
        }
        rows.push(row(
            "B1",
            "canon_derived",
            "read_state.rs: Built (graph, tree, lexicon, structural, tension index)",
            STATE,
            "replaced by the next landing's build",
            usize::from(canon_built.is_some()),
            None,
            derived_bit,
        ));
        let mut closed: Vec<&Arc<Entry>> = vec![];
        let (mut empty, mut active): (Vec<&Arc<Entry>>, Vec<&Arc<Entry>>) = (vec![], vec![]);
        for (_, e) in &st.views {
            if e.head.as_ref().is_some_and(|h| h.closed) {
                closed.push(e);
            } else if e.included.is_empty() {
                empty.push(e);
            } else {
                active.push(e);
            }
        }
        n.closed_views = closed.len();
        n.open_empty_views = empty.len();
        n.open_active_views = active.len();
        n.open_views = empty.len() + active.len();
        let map_bit = w.root();
        views_map(&mut w, &st);
        rows.push(row(
            "B1",
            "views_map",
            "publish.rs: ReadState::views",
            STATE,
            "never: a view's ref is not deleted",
            st.views.len(),
            None,
            map_bit,
        ));
        let mut ref_bits = map_bit;
        for (owner, entries) in [
            ("open_empty_view_entries", &empty),
            ("open_active_view_entries", &active),
        ] {
            let bit = w.root();
            ref_bits |= bit;
            for e in entries {
                entry_meta(&mut w, e);
            }
            rows.push(row(
                "B1",
                owner,
                "publish.rs: Entry (name, head, included, touched)",
                STATE,
                "view close",
                entries.len(),
                None,
                bit,
            ));
        }
        let heads_bit = w.root();
        plan_heads(&mut w, &st);
        n.plan_heads = st.plan_heads.len();
        rows.push(row(
            "B1",
            "plan_heads",
            "publish.rs: ReadState::plan_heads",
            STATE,
            "view close",
            n.plan_heads,
            None,
            heads_bit,
        ));
        let tags_bit = w.root();
        tags(&mut w, &st);
        rows.push(row(
            "B1",
            "tags",
            "publish.rs: ReadState::tags",
            STATE,
            "never",
            st.tags.len(),
            None,
            tags_bit,
        ));
        ref_bits |= heads_bit | tags_bit;

        // B4: what a closed view keeps, and the views' own builds
        let closed_bit = w.root();
        for e in &closed {
            entry(&mut w, e);
            n.closed_view_builds += usize::from(e.built_ok().is_some());
        }
        let builds_bit = w.root();
        for e in empty.iter().chain(&active) {
            if let Some(b) = e.built_ok()
                && !canon_built.is_some_and(|c| Arc::ptr_eq(b, c))
            {
                n.view_builds += 1;
                built(&mut w, b);
            }
        }
        rows.push(row(
            "B4",
            "view_builds",
            "read_state.rs: Entry::cell of a view",
            STATE,
            "a write to the view, a landing or view close",
            n.view_builds,
            None,
            builds_bit,
        ));
        rows.push(row(
            "B4",
            "closed_view_entries",
            "publish.rs: Entry of a closed view",
            STATE,
            "never: the ref stays",
            closed.len(),
            None,
            closed_bit,
        ));

        let other_bit = w.root();
        other_state(&mut w, &st);
        arc(&mut w, &rdy.briefs);
        if let Some(b) = canon_built {
            n.mention_scans = b.mentions.lock().unwrap_or_else(|e| e.into_inner()).len();
            n.weights_built = usize::from(b.weights.get().is_some());
        }
        rows.push(row(
            "B1",
            "other_state",
            "publish.rs: ReadState and its coordination, dismissal and foreign cells",
            STATE,
            "replaced by the next publish",
            1,
            None,
            other_bit,
        ));

        // B2: the coverage memo
        let current_list = w.root();
        st.coverage_memo.census_list(&mut w, true);
        let previous_list = w.root();
        st.coverage_memo.census_list(&mut w, false);
        let labels = st.coverage_memo.census_labels();
        let current: HashSet<&str> = labels
            .iter()
            .filter(|l| l.current)
            .map(|l| l.label.as_str())
            .collect();
        let (mut now_bits, mut before_bits) = (current_list, previous_list);
        let mut inputs: Vec<*const Materialized> = vec![];
        let mut marked: Vec<(u128, CoverageLabel)> = vec![];
        for l in &labels {
            let bit = w.root();
            if arc(&mut w, &l.memo) {
                l.memo.census(&mut w, &mut |v, m, g, set| {
                    materialized(v, m);
                    graph(v, g);
                    tension_set(v, set);
                });
            }
            let input = Arc::as_ptr(l.memo.census_input());
            let ordinal = inputs.iter().position(|x| *x == input).unwrap_or_else(|| {
                inputs.push(input);
                inputs.len() - 1
            });
            let status = match l.label.strip_prefix("view/") {
                None if l.label == "inflight" => "inflight",
                None => "canon",
                Some(name) => match st.views.get(name) {
                    None => "absent",
                    Some(e) if e.head.as_ref().is_some_and(|h| h.closed) => "closed",
                    Some(e) if e.included.is_empty() => "empty",
                    Some(_) => "active",
                },
            };
            if l.current {
                now_bits |= bit;
                n.coverage_current += 1;
            } else {
                before_bits |= bit;
                n.coverage_previous += 1;
                n.coverage_superseded_carry += usize::from(current.contains(l.label.as_str()));
                n.coverage_empty_carry += usize::from(status == "empty");
                n.coverage_closed_carry += usize::from(status == "closed");
                n.coverage_absent_carry += usize::from(status == "absent");
            }
            marked.push((
                bit,
                CoverageLabel {
                    label: l.label.clone(),
                    carry: if l.current { "current" } else { "previous" },
                    status,
                    superseded: !l.current && current.contains(l.label.as_str()),
                    source_seq: seq_text(l.memo.census_seq()),
                    input: ordinal,
                    inclusive_bytes: 0,
                    exclusive_bytes: 0,
                    estimated_bytes: 0,
                },
            ));
        }
        n.coverage_input_roots = inputs.len();
        rows.push(row(
            "B2",
            "coverage_current",
            "coverage/state.rs: CoverageMemo::entries",
            STATE,
            "the next publish moves them to the carried list",
            n.coverage_current,
            Some(8),
            now_bits,
        ));
        rows.push(row(
            "B2",
            "coverage_previous",
            "coverage/state.rs: CoverageMemo::prev",
            STATE,
            "eight newer labels",
            n.coverage_previous,
            Some(8),
            before_bits,
        ));
        let local_bit = w.root();
        n.coverage_local_entries = st.coverage_memo.census_local(&mut w);
        rows.push(row(
            "B2",
            "coverage_local",
            "coverage/state.rs: CoverageMemo::local",
            STATE,
            "the next publish",
            n.coverage_local_entries,
            None,
            local_bit,
        ));

        // B3: the as-of and proposal caches
        const SHARED_CACHE: &str = "caches every state of the handle shares";
        let (mut proposal_lru, mut landing_lru) = (vec![], vec![]);
        for (owner, list, site) in [
            (
                "proposal_cache",
                &st.as_of.proposals,
                "read_state.rs: AsOfCache::proposals",
            ),
            (
                "landing_cache",
                &st.as_of.lru,
                "read_state.rs: AsOfCache::lru",
            ),
        ] {
            let bit = w.root();
            let list = list.lock().unwrap_or_else(|e| e.into_inner());
            deque_room(&mut w, &list);
            for (hash, e) in list.iter() {
                entry(&mut w, e);
                if owner == "proposal_cache" {
                    proposal_lru.push(hash.to_string());
                } else {
                    landing_lru.push(hash.to_string());
                }
            }
            if owner == "proposal_cache" {
                n.proposal_lru = list.len();
            } else {
                n.landing_lru = list.len();
            }
            rows.push(row(
                "B3",
                owner,
                site,
                SHARED_CACHE,
                "least recently used past four entries",
                list.len(),
                Some(crate::AS_OF_CACHE_ENTRIES),
                bit,
            ));
        }
        let evicted_bit = w.root();
        let evicted = st.as_of.census_evicted();
        for e in &evicted {
            entry(&mut w, e);
        }
        n.evicted_entries_alive = evicted.len();
        rows.push(row(
            "B3",
            "evicted_entries",
            "read_state.rs: entries the caches dropped",
            "whoever still holds the entry",
            "its holder drops it",
            evicted.len(),
            None,
            evicted_bit,
        ));

        // B5: tensions, carried layers, read memos, the in-flight scope
        let set_bit = w.root();
        tension_current(&mut w, &st);
        if let Some(Ok(set)) = st.tensions.set.get() {
            n.tensions = set.len();
        }
        rows.push(row(
            "B5",
            "tension_current",
            "tensions/set.rs: TensionCell::set",
            STATE,
            "the next publish that moves a tension input",
            n.tensions,
            None,
            set_bit,
        ));
        let predecessor_bit = w.root();
        n.tension_predecessors = tension_predecessor(&mut w, &st);
        rows.push(row(
            "B5",
            "tension_predecessor",
            "tensions/set.rs: TensionCell carry",
            STATE,
            "the next publish that moves a tension input",
            n.tension_predecessors,
            None,
            predecessor_bit,
        ));
        let from_bit = w.root();
        let views_built = empty.iter().chain(&active).filter_map(|e| e.built_ok());
        let mut builds: Vec<&Arc<Built>> = canon_built.into_iter().chain(views_built).collect();
        builds.sort_by_key(|b| Arc::as_ptr(b) as usize);
        builds.dedup_by_key(|b| Arc::as_ptr(b) as usize);
        for b in builds {
            n.old_structural_layers += usize::from(b.structural_from.get().is_some());
            structural_from(&mut w, b);
        }
        rows.push(row(
            "B5",
            "structural_from",
            "read_state.rs: Built::structural_from",
            STATE,
            "the build is replaced",
            n.old_structural_layers,
            None,
            from_bit,
        ));
        let memo_bit = w.root();
        read_memos(&mut w, &st);
        n.read_memo_entries = st.memo.held();
        rows.push(row(
            "B5",
            "read_memos",
            "read_state/memo.rs: ReadMemo",
            STATE,
            "the next publish (the landing memo may be kept)",
            n.read_memo_entries,
            Some(4 * crate::read_state::memo::READ_MEMO_SLOTS),
            memo_bit,
        ));
        let inflight_bit = w.root();
        inflight(&mut w, &st);
        n.inflight_changes = st.inflight_cell.set_ok().map_or(0, |s| s.changes.len());
        rows.push(row(
            "B5",
            "inflight",
            "read_state.rs: InflightCell",
            STATE,
            "a publish that moves the in-flight set",
            n.inflight_changes,
            None,
            inflight_bit,
        ));

        // B6: briefings and canon's version steps
        let brief_bit = w.root();
        n.brief_table_capacity = rdy.briefs.census(&mut w);
        n.brief_records = rdy.briefs.len();
        n.brief_entries = rdy.briefs.entries();
        rows.push(row(
            "B6",
            "brief_registry",
            "brief.rs: BriefRegistry",
            "the open project",
            "the least recently used past the cap; close",
            n.brief_records,
            Some(crate::brief::BRIEF_REGISTRY_CAP),
            brief_bit,
        ));
        let steps_bit = w.root();
        (n.canon_steps, n.canon_step_capacity) = rdy.canon_step_cache.census(&mut w);
        let [taken, returned, step_clears] = rdy.canon_step_cache.census_calls();
        (n.canon_steps_taken, n.canon_steps_returned) = (taken, returned);
        rows.push(row(
            "B6",
            "canon_steps",
            "history.rs: StepCache",
            SHARED_CACHE,
            "a step is written again, the cap or a reindex",
            n.canon_steps,
            Some(1 << 18),
            steps_bit,
        ));

        // B7
        let vpos_bit = w.root();
        [n.vpos_positions, n.vpos_tag_marks, n.vpos_landing_marks] = st
            .vpos
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .census(&mut w);
        rows.push(row(
            "B7",
            "version_positions",
            "version.rs: VposCache",
            SHARED_CACHE,
            "cleared when full",
            n.vpos_positions,
            Some(1024),
            vpos_bit,
        ));
        let touched_bit = w.root();
        (n.proposal_touched_sets, n.proposal_touched_ids) =
            crate::inflight::census_proposal_touched(&st.proposal_touched, &mut w);
        rows.push(row(
            "B7",
            "proposal_touched",
            "inflight.rs: ProposalTouched",
            SHARED_CACHE,
            "cleared when full",
            n.proposal_touched_sets,
            Some(1024),
            touched_bit,
        ));

        // B8: the store's caches and the drift texts
        let (map_entries, map_bytes) = reader.map_cache_stats_for_tests();
        (n.store_map_entries, n.store_map_bytes) = (map_entries, map_bytes);
        let maps_bit = w.root();
        reader.visit_cached_maps(&mut |maps, order| {
            hash_table(&mut w, maps);
            deque_room(&mut w, order);
            for (map, _) in maps.values() {
                if arc(&mut w, map) {
                    btree_map(&mut w, map);
                    for block in map.keys() {
                        id(&mut w, block);
                    }
                }
            }
        });
        rows.push(row(
            "B8",
            "store_map_cache",
            "rdy-store/snapshot.rs: MapCache",
            "the open store",
            "past its byte budget, or a reindex",
            map_entries,
            Some(rdy_store::snapshot::MAP_CACHE_BYTES),
            maps_bit,
        ));
        n.index_cache_bytes = reader.index_cache_bytes();
        rows.push(unreconciled(
            row(
                "B8",
                "index_page_cache",
                "rdy-store/index.rs: redb page cache (its counters may count a page twice)",
                "the open index",
                "past its budget, or a reindex",
                0,
                Some(rdy_store::index::INDEX_CACHE_BYTES),
                0,
            ),
            n.index_cache_bytes,
        ));
        let included_bit = w.root();
        let (mut names, mut hashes) = (0, 0);
        let table = reader.visit_included_sets(&mut |name, set| {
            names += 1;
            hashes += set.len();
            string(&mut w, name);
            if arc(&mut w, set) {
                vec_room(&mut w, set);
            }
        });
        if table > 0 {
            let slot = size_of::<(String, ((Hash, Arc<Vec<Hash>>), u64))>() + 1;
            let buckets = (table * 8 / 7).next_power_of_two();
            let at = std::ptr::from_ref(rdy) as usize + 7;
            w.unit(at, buckets * slot, Sizing::Model);
        }
        (n.included_set_names, n.included_set_hashes) = (names, hashes);
        rows.push(row(
            "B8",
            "included_sets",
            "rdy-store/store.rs: IncludedSets",
            "the open store",
            "the least recently read past the cap, or a reindex",
            names,
            Some(rdy_store::StoreReader::INCLUDED_SETS_MAX),
            included_bit,
        ));
        let drift_bit = w.root();
        if let Some(Ok(set)) = st.tensions.set.get() {
            let texts = set.writes.texts();
            let stats = texts.stats();
            (n.drift_entries, n.drift_bytes) = (stats.entries(), stats.bytes);
            texts.census(&mut w);
        }
        rows.push(row(
            "B8",
            "drift_texts",
            "tensions/drift.rs: TextCache",
            "the tension set's writes",
            "least recently used past its caps; the set is rebuilt",
            n.drift_entries,
            Some(crate::tensions::drift::DRIFT_CACHE_BYTES),
            drift_bit,
        ));

        // B9: what outlives the published state
        let logged_bit = w.root();
        n.logged_is_current = rdy.logged.as_ref().is_some_and(|l| Arc::ptr_eq(l, &st));
        let logged = rdy.logged.as_ref().filter(|l| !Arc::ptr_eq(l, &st));
        if let Some(l) = logged {
            whole_state(&mut w, l);
        }
        rows.push(row(
            "B9",
            "logged_state",
            "publish.rs: Rdy::logged",
            "the writer",
            "the next batch's transitions",
            usize::from(logged.is_some()),
            Some(1),
            logged_bit,
        ));
        let held_bit = w.root();
        for h in held {
            whole_state(&mut w, h);
        }
        n.held_readers = held.len();
        rows.push(row(
            "B9",
            "held_readers",
            "states a reader still holds",
            "the reader",
            "the reader drops it",
            held.len(),
            None,
            held_bit,
        ));

        n.pending_proposals = reader.open_proposal_refs().map_or(0, |r| r.len());
        n.clear_calls = st.as_of.census_clears() + step_clears;

        // the required state, charged content first, then derived, then refs; what the capped
        // map cache reaches too is left to the caches' own term
        let capped = maps_bit;
        let (content_all, content_model) = w.only(content, capped);
        let (derived_all, derived_model) = w.only(derived_bit, content | capped);
        let (refs_all, refs_model) = w.only(ref_bits, content | derived_bit | capped);
        let current = content | derived_bit | ref_bits;
        let (content_bytes, derived_bytes, refs_bytes) = (
            content_all - content_model,
            derived_all - derived_model,
            refs_all - refs_model,
        );
        let required = RequiredState {
            total: content_bytes + derived_bytes + refs_bytes,
            canon_content_bytes: content_bytes,
            canon_derived_bytes: derived_bytes,
            current_ref_bytes: refs_bytes,
            estimated: RequiredEstimate {
                total: content_model + derived_model + refs_model,
                canon_content_bytes: content_model,
                canon_derived_bytes: derived_model,
                current_ref_bytes: refs_model,
            },
            capped_overlap_bytes: w
                .units
                .values()
                .filter(|u| !u.model && u.roots & current != 0 && u.roots & capped != 0)
                .map(|u| u.bytes as u64)
                .sum(),
        };
        let closed_ref_bytes = w.only(closed_bit, current).0;
        let (maps_all, maps_model) = w.only(capped, 0);
        let reconciled = maps_all - maps_model;
        let capped_caches = CappedCaches {
            reconciled_bytes: reconciled,
            unreconciled_bytes: n.index_cache_bytes as u64
                + maps_model.max((n.store_map_bytes as u64).saturating_sub(reconciled)),
        };
        if let Some(units) = units {
            units.extend(
                w.units
                    .iter()
                    .filter(|(_, u)| !u.model)
                    .map(|(at, u)| MeasuredUnit {
                        at: *at,
                        bytes: u.bytes,
                        required: u.roots & current != 0 && u.roots & capped == 0,
                        capped: u.roots & capped != 0,
                    }),
            );
        }

        let mut edges = CoverageEdges::default();
        let (mut superseded, mut inactive) = (0, 0);
        for (bit, l) in &mut marked {
            let (all, model) = w.only(*bit, 0);
            let (_, exclusive, estimated) = w.of(*bit);
            l.inclusive_bytes = all - model;
            l.exclusive_bytes = exclusive - estimated;
            l.estimated_bytes = estimated;
            if l.superseded {
                superseded |= *bit;
                edges.superseded_labels += 1;
            }
            if l.carry == "previous" && matches!(l.status, "empty" | "closed" | "absent") {
                inactive |= *bit;
                edges.inactive_labels += 1;
            }
        }
        let freed = |roots| {
            let (_, exclusive, estimated) = w.of(roots);
            (exclusive - estimated, estimated)
        };
        (
            edges.superseded_freed_bytes,
            edges.superseded_estimated_bytes,
        ) = freed(superseded);
        (edges.inactive_freed_bytes, edges.inactive_estimated_bytes) = freed(inactive);
        (edges.both_freed_bytes, edges.both_estimated_bytes) = freed(superseded | inactive);

        let owners = rows
            .into_iter()
            .map(|r| {
                let (inclusive, exclusive, modelled) = w.of(r.bits);
                OwnerRow {
                    branch: r.branch,
                    owner: r.owner.to_string(),
                    allocation_site: r.site,
                    root: r.root,
                    release: r.release,
                    entries: r.entries,
                    cap: r.cap,
                    inclusive_bytes: inclusive,
                    shared_bytes: inclusive - exclusive,
                    exclusive_bytes: exclusive,
                    modelled_bytes: modelled,
                    unreconciled_bytes: r.unreconciled,
                }
            })
            .collect();
        let (mut unique, mut modelled, mut overhead) = (0u64, 0u64, 0u64);
        for u in w.units.values() {
            unique += u.bytes as u64;
            if u.model {
                modelled += u.bytes as u64;
            }
            overhead += ((u.bytes + 8).next_multiple_of(16).max(32) - u.bytes) as u64;
        }
        let scratch = before
            .zip(live())
            .map(|(before, now)| now.saturating_sub(before));
        MemoryCensus {
            seq: seq_text(st.seq),
            canon_head: st.canon_head.map(|h| h.to_string()),
            roots: Roots {
                state: address(&st),
                canon_entry: address(&st.canon),
                canon_build: canon_built.map(address).unwrap_or_default(),
            },
            counts: n,
            required_state_bytes: required,
            capped_caches,
            closed_ref_bytes,
            owners,
            coverage_labels: marked.into_iter().map(|(_, l)| l).collect(),
            coverage_edges: edges,
            proposal_lru,
            landing_lru,
            callers: callers(),
            unique_requested_bytes: unique,
            modelled_bytes: modelled,
            allocator_overhead_bytes: overhead,
            scratch_bytes: scratch,
        }
    }

    fn materialized_content(v: &mut dyn Visit, m: &Arc<Materialized>) {
        arc(v, m);
        m.census_content(v);
    }
}
