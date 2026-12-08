//! The state layer of coverage (FW-CH1, FW-CV4, FW-CH6, FW-CH7): the structural layer with
//! the dismissed mentions settled, plus the Consistent issues of the tensions the scope counts
//! and the Current issues of its suspects.
use super::kinds::{KindCount, kinds_of};
use super::model::*;
use super::score::{Rollup, RollupSums};
use super::structural::{CxMemo, EntryCx, entry_of, structural_in, structural_of};
use crate::error::E_BAD_INPUT;
use crate::lexicon::Lexicon;
use crate::read_state::{Built, Entry};
use crate::tensions::set::TensionSet;
use crate::tensions::{SideRef, Tension, TensionStatus, tension_label};
use crate::{Materialized, RdyError, ReadState, Scope};
use rdy_graph::{Graph, Suspect};
use rdy_model::{BlockId, Hash};
use serde::Serialize;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

thread_local! {
    static STATE_LAYER_BUILDS: Cell<u64> = const { Cell::new(0) };
    static ROLLUP_WALKS: Cell<u64> = const { Cell::new(0) };
    static SUSPECT_WALKS: Cell<u64> = const { Cell::new(0) };
    static DISMISSALS_VISITED: Cell<u64> = const { Cell::new(0) };
}

/// Test hook: this thread's count of dismissed mentions the state layer visited. A layer
/// applied to some blocks visits only the dismissals of those blocks.
#[doc(hidden)]
pub fn mention_dismissals_visited() -> u64 {
    DISMISSALS_VISITED.with(Cell::get)
}

/// Test hook: this thread's count of coverage inputs that read the suspects of every edge of a
/// scope's graph. Inputs carried across a write read only the blocks whose suspects can differ
/// and leave it unchanged.
#[doc(hidden)]
pub fn suspect_walks() -> u64 {
    SUSPECT_WALKS.with(Cell::get)
}

/// Test hook: this thread's count of scope rollups added up over every entry of a scope. A
/// rollup carried across a write takes out and puts in only the entries the carry rebuilt,
/// and leaves it unchanged.
#[doc(hidden)]
pub fn rollup_walks() -> u64 {
    ROLLUP_WALKS.with(Cell::get)
}

/// Test hook: this thread's count of full builds of the state layer (every counted tension and
/// every suspect applied to the whole structural layer). A carried read leaves it unchanged.
#[doc(hidden)]
pub fn state_layer_builds() -> u64 {
    STATE_LAYER_BUILDS.with(Cell::get)
}

/// Test hook: the coverage issues of `scope` built in full now, past the memo and any carry.
#[doc(hidden)]
pub fn issues_rebuilt_for_tests(st: &ReadState, scope: &Scope) -> Result<CoverageIssues, RdyError> {
    let scope = st.coverage_scope(scope)?;
    let inputs = Inputs::of(st, &scope, None)?;
    Ok(st.full_issues(&inputs))
}

/// The most scopes a state memoises coverage issues for; the oldest is dropped first.
const MEMO_SCOPES: usize = 8;

/// The coverage a state memoised, by scope label, oldest first, and the latest entry of each
/// label in the states before it, which a first read may carry from (fix round 2, FW-PF2).
#[derive(Default)]
pub(crate) struct CoverageMemo {
    entries: Mutex<VecDeque<(String, Arc<Memoised>)>>,
    /// Set when the state is made. A read that puts its label's entry in `entries` takes that
    /// label's carried entry out (r7002: the memo holds one entry a label); a test may release
    /// them all ([`CoverageMemo::release_carried`]). Never locked while `entries` is.
    prev: Mutex<Vec<(String, Arc<Memoised>)>>,
    /// perf4: the block entries briefings of this state worked out on their own, by scope
    /// label (at most [`LOCAL_CAP`] a label), so a second briefing of the state reads them.
    /// Never carried to the next state.
    local: Mutex<BTreeMap<String, LocalEntries>>,
}

/// Block entries worked out one by one; `None` for a block that is not scored.
type LocalEntries = BTreeMap<BlockId, Option<Arc<BlockEntry>>>;

/// The most block entries a state keeps per scope for briefings that work out their own.
const LOCAL_CAP: usize = 20_000;

impl CoverageMemo {
    /// An empty memo that may carry from `prev`'s entries, and, for a label `prev` did not read,
    /// from the entry `prev` could carry from (a propose publishes before its landing, and
    /// nothing reads in between). A carry checks every input against the entry, so an older
    /// entry is safe. Only the labels `keeps` keeps (r7002: [`carries_label`], over the next
    /// state's views), at most [`MEMO_SCOPES`] of them, the latest kept. `prev` is not changed.
    pub(crate) fn after(prev: &CoverageMemo, keeps: impl Fn(&str) -> bool) -> CoverageMemo {
        let mut out: VecDeque<(String, Arc<Memoised>)> = prev
            .prev
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(l, _)| keeps(l))
            .cloned()
            .collect();
        for (label, m) in prev
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(l, _)| keeps(l))
        {
            out.retain(|(l, _)| l != label);
            out.push_back((label.clone(), Arc::clone(m)));
        }
        while out.len() > MEMO_SCOPES {
            out.pop_front();
        }
        CoverageMemo {
            entries: Mutex::default(),
            prev: Mutex::new(out.into()),
            local: Mutex::default(),
        }
    }

    /// Tests only (`ReadState::release_cache_for_tests`): drops the entries this state worked
    /// out (not those it may carry from, which the states before hold).
    pub(crate) fn release(&self) {
        *self.entries.lock().unwrap_or_else(|e| e.into_inner()) = VecDeque::new();
        *self.local.lock().unwrap_or_else(|e| e.into_inner()) = BTreeMap::new();
    }

    /// Tests only (`ReadState::release_cache_for_tests`): drops the entries this state may carry
    /// from (the older states' inputs it holds). A first read then builds in full.
    pub(crate) fn release_carried(&self) {
        *self.prev.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
    }

    /// How many labels the memo may carry from (each an older state's inputs; at most
    /// [`MEMO_SCOPES`]).
    pub(crate) fn carried(&self) -> usize {
        self.prev.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// r7002: takes the carried entry of `label` out, once the label has an entry of its own;
    /// a reader that holds it keeps it. Dropped after the lock is let go.
    fn consume(&self, label: &str) {
        let gone = {
            let mut prev = self.prev.lock().unwrap_or_else(|e| e.into_inner());
            prev.iter()
                .position(|(l, _)| l == label)
                .map(|i| prev.remove(i))
        };
        drop(gone);
    }

    /// Tests only (`ReadState::coverage_labels_for_tests`): the labels this state worked out,
    /// oldest first, and those it may carry from.
    pub(crate) fn labels(&self) -> (Vec<String>, Vec<String>) {
        let current = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(l, _)| l.clone())
            .collect();
        let carried = self
            .prev
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(l, _)| l.clone())
            .collect();
        (current, carried)
    }

    /// Tests only (`ReadState::coverage_entries_for_tests`): a weak handle on each entry of
    /// `label` this memo holds, the one it worked out first, then the one it may carry from.
    pub(crate) fn weak_entries(
        &self,
        label: &str,
    ) -> Vec<std::sync::Weak<dyn std::any::Any + Send + Sync>> {
        let weak = |m: &Arc<Memoised>| -> std::sync::Weak<dyn std::any::Any + Send + Sync> {
            let w: std::sync::Weak<Memoised> = Arc::downgrade(m);
            w
        };
        let mut out: Vec<_> = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(l, _)| l == label)
            .map(|(_, m)| weak(m))
            .collect();
        out.extend(
            self.prev
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(l, _)| l == label)
                .map(|(_, m)| weak(m)),
        );
        out
    }
}

/// One scope's memoised coverage: its issues, their rollup and summary once read, and what
/// the issues were computed from. `sums` are what the rollup adds up: carried from the entry
/// before when it had them, else added up on the first rollup read.
pub(crate) struct Memoised {
    issues: Arc<CoverageIssues>,
    sums: OnceLock<RollupSums>,
    rollup: OnceLock<Arc<Rollup>>,
    summary: OnceLock<Arc<CoverageSummary>>,
    inputs: Inputs,
    /// QA only: the log end of the state that worked the entry out.
    #[cfg(feature = "qa-memory-census")]
    seq: rdy_store::segment::Location,
}

/// What a scope's coverage issues are a function of (with the pack): its structural layer, its
/// build, the tension set and the tensions the scope counts, the dismissed tensions and
/// mentions, and its suspects with presentational sources and absent targets left out.
struct Inputs {
    structural: Arc<Structural>,
    m: Arc<Materialized>,
    g: Arc<Graph>,
    tensions: Arc<TensionSet>,
    counted: Counted,
    dismissals: Arc<imbl::OrdMap<Hash, Hash>>,
    mention_dismissals: Arc<imbl::OrdMap<(BlockId, BlockId), Hash>>,
    suspects: Vec<Suspect>,
}

impl Inputs {
    /// `scope`'s inputs in `st`; `scope` is one `coverage_scope` gave. With `prev`, the inputs
    /// of the entry a carry starts from, the suspects are carried from its: only the blocks
    /// whose suspects can differ between the two graphs are read again (perf4: not a walk of
    /// every edge).
    fn of(st: &ReadState, scope: &Scope, prev: Option<&Inputs>) -> Result<Inputs, RdyError> {
        let structural = st.structural(scope)?;
        let m = st.materialized(scope)?;
        let g = st.graph(scope)?;
        Inputs::assemble(st, structural, m, g, Counted::of(st, scope), prev)
    }

    /// The inputs of materialization `m` (graph `g`, structural layer `structural`) in `st`,
    /// counting the tensions `counted` counts; `prev` as in [`Inputs::of`].
    fn assemble(
        st: &ReadState,
        structural: Arc<Structural>,
        m: Arc<Materialized>,
        g: Arc<Graph>,
        counted: Counted,
        prev: Option<&Inputs>,
    ) -> Result<Inputs, RdyError> {
        let tensions = st.tensions()?;
        // a suspect whose target the scope does not hold is its citer's dangling reference
        // (Connected), not a pin to confirm (final review M1)
        let kept = |s: &Suspect| !st.is_presentational_source(&m, s) && m.get(&s.target).is_some();
        let suspects: Vec<Suspect> = match prev {
            Some(p) if Arc::ptr_eq(&p.g, &g) => p.suspects.clone(),
            Some(p) => {
                let cand = g.suspect_candidates(&p.g);
                let mut out: Vec<Suspect> = p
                    .suspects
                    .iter()
                    .filter(|s| !cand.contains(&s.block))
                    .cloned()
                    .collect();
                for b in &cand {
                    out.extend(g.suspects_of(b).into_iter().filter(|s| kept(s)));
                }
                // the order `Graph::suspects` gives
                out.sort_by(|a, b| (&a.block, &a.target).cmp(&(&b.block, &b.target)));
                out
            }
            None => {
                SUSPECT_WALKS.with(|c| c.set(c.get() + 1));
                g.suspects().into_iter().filter(|s| kept(s)).collect()
            }
        };
        Ok(Inputs {
            structural,
            m,
            g,
            tensions,
            counted,
            dismissals: Arc::clone(&st.dismissals),
            mention_dismissals: Arc::clone(&st.mention_dismissals),
            suspects,
        })
    }

    /// What the state layer reads of these inputs.
    fn layer(&self) -> Layer<'_> {
        Layer {
            tensions: &self.tensions,
            counted: &self.counted,
            mention_dismissals: &self.mention_dismissals,
            suspects: &self.suspects,
        }
    }

    /// The tensions these inputs count, by id, in the set's order.
    fn counted(&self) -> BTreeMap<&Hash, &Arc<Tension>> {
        self.tensions
            .iter()
            .filter(|t| self.counted.counts(self.tensions.from_canon(&t.id), t))
            .map(|t| (&t.id, t))
            .collect()
    }
}

/// What the state layer applies to structural entries: the tension set and the tensions the
/// scope counts, the dismissed mentions, and the suspects (of the whole scope, or of the blocks
/// a briefing works out).
struct Layer<'a> {
    tensions: &'a TensionSet,
    counted: &'a Counted,
    mention_dismissals: &'a imbl::OrdMap<(BlockId, BlockId), Hash>,
    suspects: &'a [Suspect],
}

/// The summary of a scope's coverage that `rdy status` and `rdy_overview` show: the score, its
/// dimensions, the issue count and the open entity kinds. The same numbers as the scope's
/// [`super::CoverageReport`], without its pages, areas and issue list.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CoverageSummary {
    pub score: u32,
    pub dimensions: BTreeMap<Dimension, u32>,
    pub issues_total: usize,
    pub kinds: Vec<KindCount>,
    pub similar_kinds: Vec<Vec<String>>,
}

/// The coverage of the canon a proposal version's landing would give
/// ([`ReadState::candidate_coverage`]).
pub(crate) struct CandidateCoverage {
    /// The whole score, as a scope's rollup gives it.
    pub(crate) score: u32,
    pub(crate) issues: CoverageIssues,
}

/// A coverage read error as a reply's `coverage_error` gives it: `<code>: <message>`. A
/// coverage read error never fails a reply; the coverage is left out and this says why.
pub fn coverage_error_text(e: &RdyError) -> String {
    format!("{}: {}", e.code, e.message)
}

/// The memo key of `scope` (one `coverage_scope` gave: never a past landing or a proposal).
pub(super) fn memo_label(scope: &Scope) -> String {
    match scope {
        Scope::Canon | Scope::At(_) | Scope::Proposal(_) => "canon".to_string(),
        Scope::View(v) => format!("view/{v}"),
        Scope::Inflight => "inflight".to_string(),
    }
}

/// r7002: whether a state whose views are `views` carries the memo entry of `label` from the
/// state before: canon's and the in-flight scope's always, a view's only while it is open and
/// includes a change. An emptied, closed or absent view carries nothing; a later read of it
/// works its coverage out again. Its ref stays as it is.
pub(crate) fn carries_label(views: &imbl::HashMap<String, Arc<Entry>>, label: &str) -> bool {
    let Some(name) = label.strip_prefix("view/") else {
        return true;
    };
    views
        .get(name)
        .is_some_and(|e| !e.included.is_empty() && !e.head.as_ref().is_some_and(|h| h.closed))
}

/// Which tensions a scope counts (ledger Q5): canon counts those whose sides are all canon; a
/// view counts those too, plus those with a change side in its set; the in-flight scope counts
/// every tension. Intent and read-time tensions are never counted.
#[derive(PartialEq)]
enum Counted {
    Canon,
    View(BTreeSet<Hash>),
    All,
}

impl Counted {
    /// The tensions `scope` counts; `scope` is one `coverage_scope` gave, so a landing in it is
    /// canon's head.
    fn of(st: &ReadState, scope: &Scope) -> Counted {
        match scope {
            Scope::Canon | Scope::At(_) | Scope::Proposal(_) => Counted::Canon,
            Scope::View(v) => Counted::View(st.included(v).iter().copied().collect()),
            Scope::Inflight => Counted::All,
        }
    }

    fn counts(&self, from_canon: bool, t: &Tension) -> bool {
        if t.read_time || t.sides.iter().any(|s| matches!(s, SideRef::Intent { .. })) {
            return false;
        }
        match self {
            Counted::Canon => from_canon,
            Counted::View(set) => {
                from_canon
                    || t.sides
                        .iter()
                        .any(|s| matches!(s, SideRef::Change(c) if set.contains(c)))
            }
            Counted::All => true,
        }
    }
}

impl ReadState {
    /// True when `scope` is a landing other than canon's head: a past state, which coverage is
    /// not computed for (FW-H7).
    pub fn is_past_landing(&self, scope: &Scope) -> bool {
        matches!(scope, Scope::At(h) if Some(*h) != self.canon_head())
    }

    /// True when `scope` has no coverage: a past landing (FW-H7) or a proposal version (ls8).
    /// Overviews, briefings, fact sheets and search hits leave coverage out silently there, and
    /// a coverage filter or sort is refused (`coverage_scope`).
    pub fn coverage_left_out(&self, scope: &Scope) -> bool {
        matches!(scope, Scope::Proposal(_)) || self.is_past_landing(scope)
    }

    /// The scope coverage is computed in for `scope`: canon's head is canon. `E_BAD_INPUT` for a
    /// past landing: coverage describes the current state only, and coverage over time belongs
    /// to rdyhub (FW-H7). `E_BAD_INPUT` for a proposal version (ls8): its view, or canon, has
    /// the coverage.
    pub fn coverage_scope(&self, scope: &Scope) -> Result<Scope, RdyError> {
        match scope {
            Scope::Proposal(v) => Err(RdyError::new(
                E_BAD_INPUT,
                format!(
                    "coverage is computed for canon and views, not for proposal:{}",
                    v.short()
                ),
                "ask for the proposal's view, or canon",
            )),
            Scope::At(h) if self.is_past_landing(scope) => Err(RdyError::new(
                E_BAD_INPUT,
                format!("coverage is computed for the current state only, not at landing:{h}"),
                "ask for canon or a view; coverage over time is not part of rdy core",
            )),
            Scope::At(_) => Ok(Scope::Canon),
            other => Ok(other.clone()),
        }
    }

    /// The coverage issues of `scope` in all six dimensions, per scored block, each block's
    /// issues in the closed order. Memoised per state and scope. Canon's head is canon;
    /// `E_BAD_INPUT` for a past landing (`coverage_scope`).
    #[cfg_attr(feature = "qa-memory-census", track_caller)]
    pub fn coverage_issues(&self, scope: &Scope) -> Result<Arc<CoverageIssues>, RdyError> {
        #[cfg(feature = "qa-memory-census")]
        crate::tensions::set::census::caller(
            "coverage_issues",
            scope,
            std::panic::Location::caller(),
            file!(),
        );
        Ok(Arc::clone(&self.memoised(scope)?.issues))
    }

    /// The score and dimensions of `scope`'s coverage, read from the memoised issues: what a
    /// write reply's coverage change reads (no entity kinds, fix round 3). Memoised per state
    /// and scope. `E_BAD_INPUT` for a past landing.
    #[cfg_attr(feature = "qa-memory-census", track_caller)]
    pub fn scope_rollup(&self, scope: &Scope) -> Result<Arc<Rollup>, RdyError> {
        #[cfg(feature = "qa-memory-census")]
        crate::tensions::set::census::caller(
            "scope_rollup",
            scope,
            std::panic::Location::caller(),
            file!(),
        );
        let memo = self.memoised(scope)?;
        if let Some(r) = memo.rollup.get() {
            return Ok(Arc::clone(r));
        }
        let sums = memo.sums.get_or_init(|| {
            ROLLUP_WALKS.with(|c| c.set(c.get() + 1));
            let mut sums = RollupSums::new(&self.pack);
            for e in memo.issues.blocks.values() {
                sums.add(e);
            }
            sums
        });
        let r = Arc::new(sums.rollup(&self.pack));
        Ok(Arc::clone(memo.rollup.get_or_init(|| r)))
    }

    /// The summary of `scope`'s coverage: what its report gives for the score, the dimensions,
    /// the issue count and the kinds, read from the memoised issues without cloning, placing or
    /// sorting any of them. Memoised per state and scope. `E_BAD_INPUT` for a past landing.
    #[cfg_attr(feature = "qa-memory-census", track_caller)]
    pub fn coverage_summary(&self, scope: &Scope) -> Result<Arc<CoverageSummary>, RdyError> {
        #[cfg(feature = "qa-memory-census")]
        crate::tensions::set::census::caller(
            "coverage_summary",
            scope,
            std::panic::Location::caller(),
            file!(),
        );
        let scope = &self.coverage_scope(scope)?;
        let intrinsic = self.intrinsic_summary(scope)?;
        // ck3: a source fact moves the displayed numbers only, never the memoised ones
        let shown = self.display_coverage_issues(scope)?;
        if Arc::ptr_eq(&shown, &self.memoised(scope)?.issues) {
            return Ok(intrinsic);
        }
        let whole = super::score::rollup(&self.pack, shown.blocks.values());
        Ok(Arc::new(CoverageSummary {
            score: whole.score,
            dimensions: whole.dimensions,
            issues_total: shown.blocks.values().map(|e| e.issues.len()).sum(),
            kinds: intrinsic.kinds.clone(),
            similar_kinds: intrinsic.similar_kinds.clone(),
        }))
    }

    /// The summary of the memoised (intrinsic) issues of `scope`, a scope `coverage_scope` gave.
    fn intrinsic_summary(&self, scope: &Scope) -> Result<Arc<CoverageSummary>, RdyError> {
        let memo = self.memoised(scope)?;
        if let Some(s) = memo.summary.get() {
            return Ok(Arc::clone(s));
        }
        let whole = self.scope_rollup(scope)?;
        let issues_total = memo.issues.blocks.values().map(|e| e.issues.len()).sum();
        let m = self.materialized(scope)?;
        let (kinds, similar_kinds) = kinds_of(&m);
        let s = Arc::new(CoverageSummary {
            score: whole.score,
            dimensions: whole.dimensions.clone(),
            issues_total,
            kinds,
            similar_kinds,
        });
        Ok(Arc::clone(memo.summary.get_or_init(|| s)))
    }

    /// The memo entry of `scope`, built on first read.
    fn memoised(&self, scope: &Scope) -> Result<Arc<Memoised>, RdyError> {
        Ok(self
            .memo_entry(scope, true)?
            .expect("a full memo read always gives an entry"))
    }

    /// The memoised coverage issues of `scope` when they are memoised already or a carry from
    /// the entry before gives them; `None` when only a full build of the whole scope would
    /// (perf4: a briefing then works out its own blocks' entries instead). `E_BAD_INPUT` for a
    /// past landing.
    #[cfg_attr(feature = "qa-memory-census", track_caller)]
    pub(crate) fn coverage_issues_if_cheap(
        &self,
        scope: &Scope,
    ) -> Result<Option<Arc<CoverageIssues>>, RdyError> {
        #[cfg(feature = "qa-memory-census")]
        crate::tensions::set::census::caller(
            "coverage_issues_if_cheap",
            scope,
            std::panic::Location::caller(),
            file!(),
        );
        Ok(self
            .memo_entry(scope, false)?
            .map(|m| Arc::clone(&m.issues)))
    }

    /// The memo entry of `scope`: memoised, or carried from the entry before, or (when `full`)
    /// built in full; `None` when none of these is allowed.
    fn memo_entry(&self, scope: &Scope, full: bool) -> Result<Option<Arc<Memoised>>, RdyError> {
        let scope = &self.coverage_scope(scope)?;
        let label = memo_label(scope);
        {
            let memo = self
                .coverage_memo
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((_, hit)) = memo.iter().find(|(l, _)| *l == label) {
                return Ok(Some(Arc::clone(hit)));
            }
        }
        let prev: Option<Arc<Memoised>> = self
            .coverage_memo
            .prev
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(l, _)| *l == label)
            .map(|(_, p)| Arc::clone(p));
        let prev = prev.as_ref();
        // perf4: when only a full build would give the entry, a caller that does not want one
        // pays for no inputs (the suspects are a walk of the whole graph)
        if !full && !prev.is_some_and(|p| self.may_carry(scope, p)) {
            return Ok(None);
        }
        #[cfg(test)]
        seam::inputs()?;
        let inputs = Inputs::of(self, scope, prev.map(|p| &p.inputs))?;
        let built = match prev.and_then(|p| self.carried_issues(scope, p, &inputs)) {
            Some(Carried::Same) => Arc::clone(prev.expect("a carry needs the entry before")),
            Some(Carried::Issues(issues, sums)) => Arc::new(Memoised {
                issues: Arc::new(issues),
                sums: sums.map(OnceLock::from).unwrap_or_default(),
                rollup: OnceLock::new(),
                summary: OnceLock::new(),
                inputs,
                #[cfg(feature = "qa-memory-census")]
                seq: self.seq,
            }),
            None if !full => return Ok(None),
            None => Arc::new(Memoised {
                issues: Arc::new(self.full_issues(&inputs)),
                sums: OnceLock::new(),
                rollup: OnceLock::new(),
                summary: OnceLock::new(),
                inputs,
                #[cfg(feature = "qa-memory-census")]
                seq: self.seq,
            }),
        };
        #[cfg(test)]
        seam::before_install();
        let mut memo = self
            .coverage_memo
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // a reader that raced this one may have put the label's entry in first
        let entry = match memo.iter().find(|(l, _)| *l == label) {
            Some((_, hit)) => Arc::clone(hit),
            None => {
                memo.push_back((label.clone(), Arc::clone(&built)));
                while memo.len() > MEMO_SCOPES {
                    memo.pop_front();
                }
                built
            }
        };
        drop(memo);
        // r7002: the label has its entry now, so the carried one is superseded (a `Same` carry
        // keeps it through that entry); `prev` is locked only once `entries` is let go
        self.coverage_memo.consume(&label);
        Ok(Some(entry))
    }

    /// The structural layer of `scope`, memoised on its build.
    pub(crate) fn structural(&self, scope: &Scope) -> Result<Arc<Structural>, RdyError> {
        let built = self.built(scope)?;
        if let Some(s) = built.structural.get() {
            return Ok(Arc::clone(s));
        }
        let s = Arc::new(structural_of(self, scope)?);
        Ok(Arc::clone(built.structural.get_or_init(|| s)))
    }

    /// The coverage of `built`, the canon that landing a proposal version with changes
    /// `changes` would give (canon's build with their ops applied): its issues and its score,
    /// worked out as a view's are, the version's changes counted as a view counts its own
    /// (di5 fix round 1: what the version holds, not what its view holds now). Not memoised: a
    /// proposal version is no coverage scope (`coverage_scope`). The structural layer is
    /// `built`'s when it was carried from canon's (`Built::after`), and the suspects are carried
    /// from canon's coverage inputs when canon's coverage is memoised.
    pub(crate) fn candidate_coverage(
        &self,
        built: &Built,
        changes: &[Hash],
    ) -> Result<CandidateCoverage, RdyError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let m = Arc::clone(&built.m);
        let g = Arc::clone(built.graph.get_or_init(|| {
            Arc::new(Graph::build_with(
                m.iter(),
                Arc::clone(self.reader().tracking()),
            ))
        }));
        let lex = Arc::clone(
            built
                .lexicon
                .get_or_init(|| Arc::new(Lexicon::build(&self.pack, m.iter()))),
        );
        // nb4: the layer is built whole before it is kept; a refused build keeps nothing
        let structural = match built.structural.get() {
            Some(s) => Arc::clone(s),
            None => {
                let s = Arc::new(structural_in(&m, &g, &lex, &self.pack)?);
                Arc::clone(built.structural.get_or_init(|| s))
            }
        };
        let canon = self.memo_entry(&Scope::Canon, false)?;
        let inputs = Inputs::assemble(
            self,
            structural,
            m,
            g,
            Counted::View(changes.iter().copied().collect()),
            canon.as_deref().map(|c| &c.inputs),
        )?;
        let issues = self.full_issues(&inputs);
        let mut sums = RollupSums::new(&self.pack);
        for e in issues.blocks.values() {
            sums.add(e);
        }
        Ok(CandidateCoverage {
            score: sums.rollup(&self.pack).score,
            issues,
        })
    }

    /// The coverage issues of `inputs` built in full: the structural layer with the dismissed
    /// mentions settled, then every counted tension and every suspect applied. Counted by
    /// [`state_layer_builds`].
    fn full_issues(&self, inputs: &Inputs) -> CoverageIssues {
        STATE_LAYER_BUILDS.with(|c| c.set(c.get() + 1));
        let mut blocks = inputs.structural.blocks.clone();
        self.apply_state(&mut blocks, &inputs.layer(), None);
        CoverageIssues {
            blocks,
            mentions: inputs.structural.mentions.clone(),
        }
    }

    /// Whether a carry from `prev` can give the coverage issues of `scope` (what
    /// [`ReadState::carried_issues`] checks first, read without building anything): the
    /// dismissed tensions and mentions are `prev`'s, and the structural layer is `prev`'s or
    /// carried from it.
    fn may_carry(&self, scope: &Scope, prev: &Memoised) -> bool {
        let was = &prev.inputs;
        if !Arc::ptr_eq(&was.dismissals, &self.dismissals)
            || !Arc::ptr_eq(&was.mention_dismissals, &self.mention_dismissals)
        {
            return false;
        }
        let Ok(built) = self.built(scope) else {
            return false;
        };
        match (built.structural.get(), built.structural_from.get()) {
            (Some(s), _) if Arc::ptr_eq(s, &was.structural) => true,
            (Some(_), Some((from, _))) => Arc::ptr_eq(from, &was.structural),
            _ => false,
        }
    }

    /// Fix round 2 (FW-PF2): `prev`, the issues of the same scope in the state this one was
    /// published after, carried to `inputs`: equal to [`ReadState::full_issues`]. The blocks
    /// whose entries can differ are those the structural carry recomputed (or none, when the
    /// layer is the same), those of each counted tension added, removed or changed, and those
    /// of each suspect when the suspects changed; only their entries are rebuilt. `None` (a
    /// full build follows) when the dismissed tensions or mentions changed, or the structural
    /// layer is neither `prev`'s nor carried from it.
    fn carried_issues(&self, scope: &Scope, prev: &Memoised, inputs: &Inputs) -> Option<Carried> {
        let was = &prev.inputs;
        if !Arc::ptr_eq(&was.dismissals, &inputs.dismissals)
            || !Arc::ptr_eq(&was.mention_dismissals, &inputs.mention_dismissals)
        {
            return None;
        }
        let mut dirty: BTreeSet<BlockId> = if Arc::ptr_eq(&was.structural, &inputs.structural) {
            BTreeSet::new()
        } else {
            let built = self.built(scope).ok()?;
            let (from, dirty) = built.structural_from.get()?;
            if !Arc::ptr_eq(from, &was.structural) {
                return None;
            }
            (**dirty).clone()
        };
        let same_counted = was.counted == inputs.counted;
        if !same_counted
            && let (Counted::View(a), Counted::View(b)) = (&was.counted, &inputs.counted)
        {
            // perf4: a view's write adds a change to its set; a tension's count can change only
            // when one of its sides is a change that came or went
            for c in a.symmetric_difference(b) {
                for set in [&was.tensions, &inputs.tensions] {
                    for t in set.involving_change(c) {
                        dirty.extend(t.blocks());
                    }
                }
            }
        }
        if same_counted
            || matches!(
                (&was.counted, &inputs.counted),
                (Counted::View(_), Counted::View(_))
            )
        {
            // perf4: the tensions the two sets differ in, the structure they share skipped,
            // instead of a walk of every tension of both
            if !Arc::ptr_eq(&was.tensions, &inputs.tensions) {
                for (old, new) in was.tensions.changed(&inputs.tensions) {
                    if let Some(t) = old
                        && was.counted.counts(was.tensions.from_canon(&t.id), t)
                    {
                        dirty.extend(t.blocks());
                    }
                    if let Some(u) = new
                        && inputs.counted.counts(inputs.tensions.from_canon(&u.id), u)
                    {
                        dirty.extend(u.blocks());
                    }
                }
            }
        } else {
            let (before, after) = (was.counted(), inputs.counted());
            for (id, t) in &before {
                match after.get(id) {
                    Some(u) if Arc::ptr_eq(u, t) || u == t => {}
                    Some(u) => {
                        dirty.extend(t.blocks());
                        dirty.extend(u.blocks());
                    }
                    None => dirty.extend(t.blocks()),
                }
            }
            for (id, t) in &after {
                if !before.contains_key(id) {
                    dirty.extend(t.blocks());
                }
            }
        }
        if was.suspects != inputs.suspects {
            // the blocks of the suspects that came, went or changed (perf4: not of every one)
            let key = |s: &'_ Suspect| (s.block.clone(), s.target.clone(), s.reason.clone());
            let a: BTreeSet<_> = was.suspects.iter().map(key).collect();
            let b: BTreeSet<_> = inputs.suspects.iter().map(key).collect();
            dirty.extend(
                a.symmetric_difference(&b)
                    .map(|(block, _, _)| block.clone()),
            );
        }
        let sums = prev.sums.get().filter(|s| s.fits(&self.pack)).copied();
        if dirty.is_empty() {
            return Some(if Arc::ptr_eq(&was.m, &inputs.m) {
                Carried::Same
            } else {
                Carried::Issues((*prev.issues).clone(), sums)
            });
        }
        let mut blocks = prev.issues.blocks.clone();
        for id in &dirty {
            match inputs.structural.blocks.get(id) {
                Some(e) => {
                    blocks.insert(id.clone(), e.clone());
                }
                None => {
                    blocks.remove(id);
                }
            }
        }
        self.apply_state(&mut blocks, &inputs.layer(), Some(&dirty));
        // the rollup's sums: the old entries of the rebuilt blocks out, their new ones in
        let sums = sums.map(|mut s| {
            for id in &dirty {
                if let Some(e) = prev.issues.blocks.get(id) {
                    s.sub(e);
                }
                if let Some(e) = blocks.get(id) {
                    s.add(e);
                }
            }
            s
        });
        Some(Carried::Issues(
            CoverageIssues {
                blocks,
                mentions: inputs.structural.mentions.clone(),
            },
            sums,
        ))
    }

    /// Applies the state layer of `inputs` to `blocks` (structural entries): the dismissed
    /// mentions settled, the Consistent issue of each counted tension on each block it
    /// involves, and the Current issue of each suspect on its block; only to the blocks in
    /// `only`, when given.
    fn apply_state(
        &self,
        blocks: &mut imbl::OrdMap<BlockId, BlockEntry>,
        inputs: &Layer<'_>,
        only: Option<&BTreeSet<BlockId>>,
    ) {
        let wanted = |b: &BlockId| only.is_none_or(|o| o.contains(b));
        let mut touched: BTreeSet<BlockId> = BTreeSet::new();

        // a dismissed mention is settled: its check stays, its issue goes (D-E6JD1); for some
        // blocks, only their own dismissals, read by range (the map is keyed by block first)
        let dismissed: Box<dyn Iterator<Item = &(BlockId, BlockId)>> = match only {
            Some(o) => Box::new(o.iter().flat_map(|b| {
                inputs
                    .mention_dismissals
                    .range((b.clone(), BlockId::MIN)..)
                    .map(|(k, _)| k)
                    .take_while(move |(x, _)| x == b)
            })),
            None => Box::new(inputs.mention_dismissals.keys()),
        };
        for (block, entity) in dismissed {
            DISMISSALS_VISITED.with(|c| c.set(c.get() + 1));
            if let Some(e) = blocks.get_mut(block) {
                let subject = entity.to_string();
                e.issues.retain(|i| {
                    !(i.code == IssueCode::UnlinkedMention
                        && i.subject.as_deref() == Some(subject.as_str()))
                });
            }
        }

        // Consistent: each counted tension, once per block it involves; for some blocks, the
        // tensions that involve them, by id as the set lists them (perf4: not every tension)
        let set = inputs.tensions;
        let involving: Option<Vec<Arc<Tension>>> = only.map(|o| set.involving_blocks(o));
        let tensions: Box<dyn Iterator<Item = &Arc<Tension>>> = match &involving {
            Some(found) => Box::new(found.iter()),
            None => Box::new(set.iter()),
        };
        for t in tensions {
            if !inputs.counted.counts(set.from_canon(&t.id), t) {
                continue;
            }
            let mine: Vec<BlockId> = t.blocks().into_iter().filter(|b| wanted(b)).collect();
            let label = tension_label(&t.id);
            let (code, fix, dismissed) = match self.tension_status(t) {
                // resolved by a live deviation (repo links, D-8VJAZ): no issue
                TensionStatus::Deviated(_) => continue,
                TensionStatus::Open => (
                    IssueCode::OpenTension,
                    fix_open_tension(&label, t.kind.name()),
                    None,
                ),
                TensionStatus::Dismissed(review) => (
                    IssueCode::DismissedTension,
                    fix_dismissed_tension(&label),
                    Some(match self.dismissal_info(&review) {
                        Some(d) => Dismissal {
                            review: d.review,
                            actor: d.actor,
                            reason: d.reason,
                        },
                        None => Dismissal {
                            review: review.to_string(),
                            actor: String::new(),
                            reason: String::new(),
                        },
                    }),
                ),
            };
            for b in mine {
                if let Some(e) = blocks.get_mut(&b) {
                    let mut issue = CoverageIssue::new(&b, code, Some(label.clone()), fix.clone());
                    issue.dismissed = dismissed.clone();
                    e.issues.push(issue);
                    touched.insert(b);
                }
            }
        }

        // Current: each suspect on its block, presentational sources left out
        for s in inputs.suspects {
            if !wanted(&s.block) {
                continue;
            }
            if let Some(e) = blocks.get_mut(&s.block) {
                e.issues.push(CoverageIssue::new(
                    &s.block,
                    IssueCode::OpenSuspect,
                    Some(s.target.to_string()),
                    fix_open_suspect(&s.block, &s.target),
                ));
                touched.insert(s.block.clone());
            }
        }

        let no_paths = Default::default();
        for b in touched {
            if let Some(e) = blocks.get_mut(&b) {
                sort_issues(&mut e.issues, &no_paths);
            }
        }
    }
}

thread_local! {
    static LOCAL_ENTRIES: Cell<u64> = const { Cell::new(0) };
}

/// Test hook: this thread's count of block entries briefings worked out on their own, with no
/// memoised coverage to read (perf4).
#[doc(hidden)]
pub fn local_entries() -> u64 {
    LOCAL_ENTRIES.with(Cell::get)
}

/// The coverage entries a briefing reads (perf4): the scope's memoised issues when they are
/// memoised or a carry gives them, else the entries of the blocks the briefing asks for,
/// worked out one by one from the state. Either way an entry equals the one a full build of
/// the scope gives; a block that is not scored has none.
pub(crate) struct ScopedEntries {
    memo: Option<Arc<CoverageIssues>>,
    local: LocalEntries,
    /// What the batches worked out so far share, for the scope (by memo label) they read:
    /// the tensions it counts and the entry context's memo, built once per briefing.
    shared: Option<(String, Arc<Counted>, CxMemo)>,
    /// ck3: the displayed entries of the blocks that cite a source, with the source facts read.
    display: crate::source_exists::DisplayOverlay,
}

impl ScopedEntries {
    /// The entry of block `id`: memoised, or worked out by [`ReadState::fill_entries`].
    pub(crate) fn get(&self, id: &BlockId) -> Option<&BlockEntry> {
        if let Some(shown) = self.display.get(id) {
            return Some(shown);
        }
        self.intrinsic(id)
    }

    /// The entry of block `id` before the source facts are added.
    pub(crate) fn intrinsic(&self, id: &BlockId) -> Option<&BlockEntry> {
        match &self.memo {
            Some(m) => m.blocks.get(id),
            None => self.local.get(id).and_then(Option::as_deref),
        }
    }
}

impl ReadState {
    /// The coverage entries of `scope` a briefing reads: memoised ones when they are cheap to
    /// have (`coverage_issues_if_cheap`), else none yet ([`ReadState::fill_entries`] works
    /// them out). It never builds the coverage of the whole scope. `E_BAD_INPUT` for a past
    /// landing.
    pub(crate) fn scoped_entries(&self, scope: &Scope) -> Result<ScopedEntries, RdyError> {
        Ok(ScopedEntries {
            memo: self.coverage_issues_if_cheap(scope)?,
            local: BTreeMap::new(),
            shared: None,
            display: Default::default(),
        })
    }

    /// [`ReadState::fill_entries`], then the displayed entries of `ids` (ck3): each block that
    /// cites a source gets the source's passing check or `source_not_found` issue. A briefing
    /// shows these; nothing that gates reads them.
    pub(crate) fn fill_display_entries<'a>(
        &self,
        scope: &Scope,
        entries: &mut ScopedEntries,
        ids: impl IntoIterator<Item = &'a BlockId> + Clone,
    ) -> Result<(), RdyError> {
        self.fill_entries(scope, entries, ids.clone())?;
        let scope = &self.coverage_scope(scope)?;
        let mut display = std::mem::take(&mut entries.display);
        let shown = display.overlay(self, scope, ids, |id| entries.intrinsic(id).cloned());
        entries.display = display;
        shown
    }

    /// Works out the entries of `ids` that `entries` does not hold yet, when it reads no memo:
    /// each block's structural entry ([`entry_of`], local queries only), then the state layer
    /// on those blocks alone: the dismissed mentions, the counted tensions that involve them and
    /// their own suspects. The cost follows `ids`, not the scope.
    pub(crate) fn fill_entries<'a>(
        &self,
        scope: &Scope,
        entries: &mut ScopedEntries,
        ids: impl IntoIterator<Item = &'a BlockId>,
    ) -> Result<(), RdyError> {
        if entries.memo.is_some() {
            return Ok(());
        }
        let scope = &self.coverage_scope(scope)?;
        let label = memo_label(scope);
        let mut new: BTreeSet<BlockId> = BTreeSet::new();
        {
            let cache = self
                .coverage_memo
                .local
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cached = cache.get(&label);
            for id in ids {
                if entries.local.contains_key(id) {
                    continue;
                }
                match cached.and_then(|c| c.get(id)) {
                    Some(e) => {
                        entries.local.insert(id.clone(), e.clone());
                    }
                    None => {
                        new.insert(id.clone());
                    }
                }
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        let m = self.materialized(scope)?;
        let g = self.graph(scope)?;
        let lex = self.lexicon(scope)?;
        let tensions = self.tensions()?;
        let (counted, memo) = match entries.shared.take() {
            Some((l, counted, memo)) if l == label => (counted, memo),
            _ => (Arc::new(Counted::of(self, scope)), CxMemo::default()),
        };
        let cx = EntryCx::resume(&m, &g, &lex, self.pack(), memo);
        let mut blocks: imbl::OrdMap<BlockId, BlockEntry> = imbl::OrdMap::new();
        let mut suspects: Vec<Suspect> = vec![];
        for id in &new {
            LOCAL_ENTRIES.with(|c| c.set(c.get() + 1));
            if let Some((entry, _)) = entry_of(&cx, id)? {
                blocks.insert(id.clone(), entry);
                // as `Inputs::of` keeps them: no presentational source, no absent target
                suspects.extend(g.suspects_of(id).into_iter().filter(|s| {
                    !self.is_presentational_source(&m, s) && m.get(&s.target).is_some()
                }));
            }
        }
        entries.shared = Some((label.clone(), Arc::clone(&counted), cx.into_memo()));
        let layer = Layer {
            tensions: &tensions,
            counted: &counted,
            mention_dismissals: &self.mention_dismissals,
            suspects: &suspects,
        };
        self.apply_state(&mut blocks, &layer, Some(&new));
        let mut worked: LocalEntries = new.into_iter().map(|id| (id, None)).collect();
        for (id, e) in blocks {
            worked.insert(id, Some(Arc::new(e)));
        }
        let mut cache = self
            .coverage_memo
            .local
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let kept = cache.entry(label).or_default();
        for (id, e) in worked {
            if kept.len() < LOCAL_CAP {
                kept.insert(id.clone(), e.clone());
            }
            entries.local.insert(id, e);
        }
        Ok(())
    }
}

/// What a carry gives: the entry before, whole (nothing it read changed), or new issues, with
/// their rollup's sums when the entry before had them.
enum Carried {
    Same,
    Issues(CoverageIssues, Option<RollupSums>),
}

#[cfg(feature = "qa-memory-census")]
mod census {
    use super::{CoverageIssues, CoverageMemo, Memoised};
    use crate::coverage::model::{BlockEntry, Structural};
    use rdy_graph::census::*;
    use rdy_model::BlockId;
    use std::sync::Arc;

    fn id(v: &mut dyn Visit, id: &BlockId) {
        text(v, id.as_str());
    }

    fn entry(v: &mut dyn Visit, e: &BlockEntry) {
        if let Some(doc) = &e.doc {
            id(v, doc);
        }
        if vec_room(v, &e.issues) {
            for i in &e.issues {
                string(v, &i.block);
                opt_string(v, &i.subject);
                string(v, &i.fix);
            }
        }
    }

    fn layer(
        v: &mut dyn Visit,
        blocks: &imbl::OrdMap<BlockId, BlockEntry>,
        mentions: &imbl::OrdMap<BlockId, imbl::OrdSet<BlockId>>,
    ) {
        ord_map(v, blocks);
        for (block, e) in blocks {
            id(v, block);
            entry(v, e);
        }
        ord_map(v, mentions);
        for (entity, naming) in mentions {
            id(v, entity);
            ord_set(v, naming);
            for block in naming {
                id(v, block);
            }
        }
    }

    impl Structural {
        /// QA only: the layer's allocations, its own `Arc` included.
        pub(crate) fn census(this: &Arc<Structural>, v: &mut dyn Visit) {
            if arc(v, this) {
                layer(v, &this.blocks, &this.mentions);
            }
        }
    }

    fn issues(v: &mut dyn Visit, i: &Arc<CoverageIssues>) {
        if arc(v, i) {
            layer(v, &i.blocks, &i.mentions);
        }
    }

    /// One label of a state's coverage memo.
    pub(crate) struct Label {
        pub(crate) label: String,
        /// Worked out by this state; else carried from a state before.
        pub(crate) current: bool,
        pub(crate) memo: Arc<Memoised>,
    }

    impl CoverageMemo {
        /// QA only: every label, the current ones first.
        pub(crate) fn census_labels(&self) -> Vec<Label> {
            let of = |label: &String, current, memo: &Arc<Memoised>| Label {
                label: label.clone(),
                current,
                memo: Arc::clone(memo),
            };
            let mut out: Vec<Label> = self
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(l, m)| of(l, true, m))
                .collect();
            out.extend(
                self.prev
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .map(|(l, m)| of(l, false, m)),
            );
            out
        }

        /// QA only: the list of current entries (`current`) or of carried ones, with each
        /// label's text (not the entries).
        pub(crate) fn census_list(&self, v: &mut dyn Visit, current: bool) {
            if current {
                let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                deque_room(v, &entries);
                for (label, _) in entries.iter() {
                    string(v, label);
                }
            } else {
                let prev = self.prev.lock().unwrap_or_else(|e| e.into_inner());
                vec_room(v, &prev);
                for (label, _) in prev.iter() {
                    string(v, label);
                }
            }
        }

        /// QA only: the block entries briefings worked out on their own.
        pub(crate) fn census_local(&self, v: &mut dyn Visit) -> usize {
            let local = self.local.lock().unwrap_or_else(|e| e.into_inner());
            btree_map(v, &local);
            let mut held = 0;
            for (label, entries) in local.iter() {
                string(v, label);
                btree_map(v, entries);
                held += entries.len();
                for (block, e) in entries {
                    id(v, block);
                    if let Some(e) = e
                        && arc(v, e)
                    {
                        entry(v, e);
                    }
                }
            }
            held
        }
    }

    /// QA only: walks the materialization, graph and tension set an entry holds.
    pub(crate) type InputWalk<'a> = dyn FnMut(
            &mut dyn Visit,
            &Arc<crate::Materialized>,
            &Arc<rdy_graph::Graph>,
            &Arc<crate::tensions::set::TensionSet>,
        ) + 'a;

    impl Memoised {
        /// QA only: the log end of the state that worked this entry out.
        pub(crate) fn census_seq(&self) -> rdy_store::segment::Location {
            self.seq
        }

        /// QA only: the materialization the entry was worked out from.
        pub(crate) fn census_input(&self) -> &Arc<crate::Materialized> {
            &self.inputs.m
        }

        /// QA only: the entry's own results and every input it keeps. `input` walks the
        /// materialization, graph and tension set it holds.
        pub(crate) fn census(&self, v: &mut dyn Visit, input: &mut InputWalk<'_>) {
            issues(v, &self.issues);
            if let Some(r) = self.rollup.get()
                && arc(v, r)
            {
                btree_map(v, &r.dimensions);
            }
            if let Some(s) = self.summary.get()
                && arc(v, s)
            {
                btree_map(v, &s.dimensions);
                if vec_room(v, &s.kinds) {
                    for k in &s.kinds {
                        string(v, &k.kind);
                    }
                }
                if vec_room(v, &s.similar_kinds) {
                    for kinds in &s.similar_kinds {
                        if vec_room(v, kinds) {
                            for k in kinds {
                                string(v, k);
                            }
                        }
                    }
                }
            }
            let i = &self.inputs;
            Structural::census(&i.structural, v);
            input(v, &i.m, &i.g, &i.tensions);
            if let super::Counted::View(changes) = &i.counted {
                btree_set(v, changes);
            }
            arc(v, &i.dismissals);
            ord_map(v, &*i.dismissals);
            arc(v, &i.mention_dismissals);
            ord_map(v, &*i.mention_dismissals);
            if vec_room(v, &i.suspects) {
                for s in &i.suspects {
                    id(v, &s.block);
                    id(v, &s.target);
                    string(v, &s.reason);
                }
            }
        }
    }
}

/// The unit tests' seams in a memo read (r7002), each for the calling thread only.
#[cfg(test)]
mod seam {
    use crate::RdyError;
    use std::cell::{Cell, RefCell};

    thread_local! {
        /// Set: the next read of a scope's inputs fails, once.
        pub(super) static FAIL_INPUTS: Cell<bool> = const { Cell::new(false) };
        /// Run once an entry is worked out, before it is put in the memo.
        pub(super) static BEFORE_INSTALL: RefCell<Option<Box<dyn FnMut()>>> =
            const { RefCell::new(None) };
    }

    pub(super) fn inputs() -> Result<(), RdyError> {
        if FAIL_INPUTS.replace(false) {
            return Err(RdyError::new(
                crate::E_INTERNAL,
                "test: the inputs cannot be read",
                "test",
            ));
        }
        Ok(())
    }

    pub(super) fn before_install() {
        BEFORE_INSTALL.with_borrow_mut(|f| {
            if let Some(f) = f {
                f();
            }
        });
    }
}

/// r7002: a read consumes the carried entry of its label only once its own entry is in the
/// memo; a read that fails or that only a full build would answer keeps it. Readers that race
/// leave one entry, and a publish during a read carries what the state held when it was made.
#[cfg(test)]
mod r7002_tests {
    use super::*;
    use crate::{Rdy, Session, WriteRequest};
    use rdy_model::Role;
    use serde_json::{Value, json};
    use std::sync::Barrier;

    fn writer() -> Session {
        Session::human("human:founder".into(), Role::Writer).unwrap()
    }

    fn approver() -> Session {
        Session::human("human:founder".into(), Role::Approver).unwrap()
    }

    fn put(r: &mut Rdy, view: &str, ops: Value) {
        r.write(
            &writer(),
            WriteRequest {
                view: view.into(),
                ops: serde_json::from_value(ops).unwrap(),
                justification: None,
                message: format!("write to {view}"),
            },
        )
        .unwrap_or_else(|e| panic!("write to {view}: {e}"));
    }

    fn doc(n: usize) -> Value {
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"title": format!("Guide {n}"), "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}},
            {"op": "create", "type": "claim", "parent": "$s", "body": format!("Fees of plan {n} are charged monthly.")},
            {"op": "create", "type": "claim", "parent": "$s", "body": format!("Refunds of plan {n} take a week.")}
        ])
    }

    fn land(r: &mut Rdy, view: &str) {
        let p = r
            .propose(&writer(), view, "t", Some("test summary"))
            .unwrap();
        r.land(&approver(), &p.id).unwrap();
    }

    fn has(labels: &[String], label: &str) -> bool {
        labels.iter().any(|l| l == label)
    }

    /// A project whose published state may carry canon's entry from before a landing that
    /// changed canon, and has not read canon itself.
    fn carrying() -> (tempfile::TempDir, Rdy) {
        let d = tempfile::tempdir().unwrap();
        let mut r = Rdy::init(d.path(), "rdy-standard").unwrap();
        put(&mut r, "work", doc(0));
        land(&mut r, "work");
        r.read().coverage_issues(&Scope::Canon).unwrap();
        put(&mut r, "work", doc(1));
        land(&mut r, "work");
        let (current, carried) = r.read().coverage_memo.labels();
        assert!(
            has(&carried, "canon") && !has(&current, "canon"),
            "{current:?} {carried:?}"
        );
        (d, r)
    }

    /// r7002: a read whose inputs fail returns the error and keeps the carried entry; the next
    /// read carries from it (no full build) and consumes it.
    #[test]
    fn r7002_a_failed_read_keeps_the_carried_entry() {
        let (_d, r) = carrying();
        let st = r.read();
        let held = st.coverage_memo.weak_entries("canon");
        seam::FAIL_INPUTS.set(true);
        let e = st.coverage_issues(&Scope::Canon).unwrap_err();
        assert_eq!(e.code, crate::E_INTERNAL);
        let (current, carried) = st.coverage_memo.labels();
        assert!(has(&carried, "canon") && !has(&current, "canon"));
        assert!(held[0].upgrade().is_some());
        let builds = state_layer_builds();
        let got = st.coverage_issues(&Scope::Canon).unwrap();
        assert_eq!(state_layer_builds(), builds, "carried, not built in full");
        assert_eq!(*got, issues_rebuilt_for_tests(&st, &Scope::Canon).unwrap());
        let (current, carried) = st.coverage_memo.labels();
        assert!(has(&current, "canon") && !has(&carried, "canon"));
        assert!(held[0].upgrade().is_none(), "the carried entry is consumed");
    }

    /// r7002: a cheap read that only a full build would answer (the carried entry read other
    /// dismissals) returns nothing and keeps the carried entry; a full read then consumes it.
    #[test]
    fn r7002_a_cheap_miss_keeps_the_carried_entry() {
        let (_d, r) = carrying();
        let st = r.read();
        {
            let mut prev = st.coverage_memo.prev.lock().unwrap();
            let (_, was) = prev.iter_mut().find(|(l, _)| l == "canon").unwrap();
            let i = &was.inputs;
            *was = Arc::new(Memoised {
                issues: Arc::clone(&was.issues),
                sums: OnceLock::new(),
                rollup: OnceLock::new(),
                summary: OnceLock::new(),
                inputs: Inputs {
                    structural: Arc::clone(&i.structural),
                    m: Arc::clone(&i.m),
                    g: Arc::clone(&i.g),
                    tensions: Arc::clone(&i.tensions),
                    counted: Counted::Canon,
                    dismissals: Arc::new(imbl::OrdMap::new()),
                    mention_dismissals: Arc::clone(&i.mention_dismissals),
                    suspects: i.suspects.clone(),
                },
                #[cfg(feature = "qa-memory-census")]
                seq: was.seq,
            });
        }
        let held = st.coverage_memo.weak_entries("canon");
        assert!(
            st.coverage_issues_if_cheap(&Scope::Canon)
                .unwrap()
                .is_none()
        );
        let (current, carried) = st.coverage_memo.labels();
        assert!(has(&carried, "canon") && !has(&current, "canon"));
        assert!(held[0].upgrade().is_some());
        let got = st.coverage_issues(&Scope::Canon).unwrap();
        assert_eq!(*got, issues_rebuilt_for_tests(&st, &Scope::Canon).unwrap());
        let (current, carried) = st.coverage_memo.labels();
        assert!(has(&current, "canon") && !has(&carried, "canon"));
        assert!(held[0].upgrade().is_none(), "the carried entry is consumed");
    }

    /// r7002: two readers that work out the same label at once, both from the carried entry,
    /// return the one entry the first put in the memo; the memo holds it once and the carried
    /// entry no longer.
    #[test]
    fn r7002_concurrent_installers_leave_one_edge() {
        let (_d, r) = carrying();
        let st = r.read();
        let held = st.coverage_memo.weak_entries("canon");
        let both = Arc::new(Barrier::new(2));
        let got: Vec<Arc<CoverageIssues>> = std::thread::scope(|s| {
            let readers: Vec<_> = (0..2)
                .map(|_| {
                    let (st, both) = (&st, Arc::clone(&both));
                    s.spawn(move || {
                        seam::BEFORE_INSTALL.set(Some(Box::new(move || {
                            both.wait();
                        })));
                        st.coverage_issues(&Scope::Canon).unwrap()
                    })
                })
                .collect();
            readers.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(Arc::ptr_eq(&got[0], &got[1]), "one entry for both");
        let (current, carried) = st.coverage_memo.labels();
        assert_eq!(current, vec!["canon".to_string()]);
        assert!(!has(&carried, "canon"), "{carried:?}");
        assert_eq!(st.coverage_memo.weak_entries("canon").len(), 1);
        assert!(held[0].upgrade().is_none(), "the carried entry is consumed");
    }

    /// r7002: a publish while a read of the published state is between working out its entry
    /// and putting it in the memo: neither waits on the other, the next state carries the
    /// entry the read started from, and the read's consumption leaves the next state's memo as
    /// it was made.
    #[test]
    fn r7002_a_publish_during_a_read_keeps_both_states_whole() {
        let (_d, mut r) = carrying();
        let st = r.read();
        let held = st.coverage_memo.weak_entries("canon");
        let (paused, go) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
        std::thread::scope(|s| {
            let reader = {
                let (st, paused, go) = (&st, Arc::clone(&paused), Arc::clone(&go));
                s.spawn(move || {
                    seam::BEFORE_INSTALL.set(Some(Box::new(move || {
                        paused.wait();
                        go.wait();
                    })));
                    st.coverage_issues(&Scope::Canon).unwrap()
                })
            };
            paused.wait();
            put(&mut r, "other", doc(2));
            let next = r.read();
            assert!(has(&next.coverage_memo.labels().1, "canon"));
            go.wait();
            reader.join().unwrap();
            let (current, carried) = st.coverage_memo.labels();
            assert!(has(&current, "canon") && !has(&carried, "canon"));
            let (current, carried) = next.coverage_memo.labels();
            assert!(has(&carried, "canon") && !has(&current, "canon"));
            let theirs = next.coverage_memo.weak_entries("canon");
            assert!(
                theirs[0].ptr_eq(&held[0]),
                "the entry the read started from"
            );
        });
    }
}
