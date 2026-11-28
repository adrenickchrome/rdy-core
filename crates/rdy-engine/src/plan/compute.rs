//! The complete items of a change plan (D-4JMPH, tb-2ZED7) and the closes the version itself
//! makes: one pure read of a version's selected changes on its canon baseline. Nothing here
//! writes, reads a clock or cuts the set to a budget.
//!
//! The document items come from the consequence path's own candidate visitor and judges
//! (`ReadState::plan_pairs`), over the net state (D-NJ2SP): intermediate edits leave nothing.
//! The code items come from the code index at the HEADs the caller captured (D-ERKCP): one per
//! cause and anchored file, closed by a later commit, where "later" is Git reachability (O5).
//! The tension items come from the open advisory tensions that involve the version (D-ME2HD,
//! D-45RG6, O21), on its recorded canon: those of its landing form there, and its in-flight
//! forms, each open until the author answers it; and the canon tensions on blocks it writes that
//! its landing form no longer has, which the version's change resolves (`updated`).
use crate::as_built::{AsBuilt, Resolver, affected};
use crate::brief::{FollowUp, effective_stable};
use crate::code_evidence::{self, anchored_files, later_touch};
use crate::code_index::{CodeRepo, code_repos};
use crate::consequence::{
    CONFLICT_FIX, NEIGHBOR_EDGE, NetState, PlanPair, conflict_message, refines_copied,
};
use crate::error::{E_ALREADY_EXISTS, E_CONFLICT_UNRESOLVED, E_LIMIT, E_STALE_BASE};
use crate::gate::{applied_ops, changes_of, prospective};
use crate::lexicon::Lexicon;
use crate::tensions::{Tension, TensionSeverity, TensionStatus, judged_on_the_net_change};
use crate::{Materialized, RdyError, ReadState, Scope};
use rdy_graph::{DerivedStatus, Graph, edges_of};
use rdy_model::decision::{DECIDED_BY, DECISION, IMPLEMENTS, REFINES, REVOKES, SUPERSEDES};
use rdy_model::engine_fields::{REAFFIRMED, reaffirmed_causes};
use rdy_model::plan::{MAX_SEALED_ITEMS, PlanAct, PlanHead, PlanKind, PlanOutcome, item_hash};
use rdy_model::{Block, BlockId, Change, FieldValue, Hash, Tracking};
use rdy_schema::as_built::BUILT_FIELD;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// The most items one plan holds: every computed item is sealed, so the seal's bound.
pub const MAX_PLAN_ITEMS: usize = MAX_SEALED_ITEMS;

/// The domain prefix of [`deleted_identity`].
pub const DELETED_DOMAIN: &[u8] = b"rdy-plan-deleted\0";

/// The edge of every code item.
const CODE_EDGE: &str = "implements";

/// The edge of every tension item.
pub const TENSION_EDGE: &str = "tension";

/// The edge of every as-built confirm item (D-YAY1G): a computed label, never a stored link kind.
pub const BUILT_EDGE: &str = "built";

/// The domain prefix of [`built_cause_hash`].
pub const BUILT_CONFIRM_DOMAIN: &[u8] = b"rdy-asbuilt-confirm-1\0";

/// The fix of [`limit_error`].
const LIMIT_FIX: &str = "split the change into smaller proposals";

/// One computed plan item. `subject` is a block id, `<configured repo>:<relative path>` for a
/// code item, or the tension's full id (64 hex) for a tension item. The hashes are the content
/// hashes an answer keeps (O4): a deleted block's is [`deleted_identity`], a code subject and a
/// tension subject have none, and a tension item's cause hash is the tension's vkey (O5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanCandidate {
    /// [`item_hash`] of the cause, the subject and the kind.
    pub id: Hash,
    pub kind: PlanKind,
    pub subject: String,
    pub cause: BlockId,
    pub edge: String,
    pub subject_hash: Option<Hash>,
    pub cause_hash: Hash,
    /// The close the version itself makes (checked before any answer), or `None` while open.
    pub close: Option<PlanOutcome>,
    /// Whether the subject is stable content: its effective lifecycle on the version's final
    /// state, else on canon (a deleted subject). Never for a code or a tension item (D-FQ7AK).
    pub stable: bool,
}

/// Every item of a version, sorted by full item hash, with the distinct code files they name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComputedPlan {
    pub items: Vec<PlanCandidate>,
    /// The distinct (repo, path) pairs of the code items.
    pub code_files: usize,
    /// No linked code repo was captured: the plan has no code item.
    pub code_unavailable: bool,
    /// The decisions a landing of the version names in its seal (D-4JMPH), sorted: the ones it
    /// creates, the targets it supersedes (whole or in part), revokes or refines, and the ones
    /// it re-affirms. Not every governing decision.
    pub decisions: Vec<BlockId>,
    /// The version re-affirms a decision: its `reaffirmed` metadata changes, or it closes a
    /// re-affirm item as re-affirmed. A landing that does seals, also with no item.
    pub reaffirms: bool,
    /// The tensions of its tension items, by id.
    pub(crate) tensions: Vec<Arc<Tension>>,
}

/// A plan [`compute_changes`] gave a propose, with what that compute read: the state it ran on
/// and its inputs. The propose carries it to readiness (`readiness::PlanSource::InHand`), whose
/// plan read uses it in place of computing the same plan again ([`CarriedPlan::on`]).
#[derive(Clone, Debug)]
pub struct CarriedPlan {
    /// The id of the state it ran on (`ReadState::memo`).
    state: u64,
    view: String,
    changes: Vec<Hash>,
    canon_at: Option<Hash>,
    heads: Vec<PlanHead>,
    first_heads: Vec<PlanHead>,
    plan: Arc<ComputedPlan>,
}

impl CarriedPlan {
    /// `plan`, which [`compute_changes`] gave on `st` for these inputs.
    pub(crate) fn of(
        st: &ReadState,
        view: &str,
        changes: &[Change],
        canon_at: Option<Hash>,
        heads: &[PlanHead],
        first_heads: &[PlanHead],
        plan: ComputedPlan,
    ) -> CarriedPlan {
        CarriedPlan {
            state: st.memo.id,
            view: view.to_string(),
            changes: changes.iter().map(Change::id).collect(),
            canon_at,
            heads: heads.to_vec(),
            first_heads: first_heads.to_vec(),
            plan: Arc::new(plan),
        }
    }

    /// The carried plan, when [`compute`] of these inputs on `st` computes the same plan: the
    /// same state, no fixed tension set (a version with no stored assessment, as
    /// [`compute_changes`] reads), and the same view, changes, canon and HEADs. None otherwise:
    /// the caller computes it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on(
        &self,
        st: &ReadState,
        view: &str,
        changes: &[Hash],
        canon_at: Option<Hash>,
        fixed: Option<&FixedTensions>,
        heads: &[PlanHead],
        first_heads: &[PlanHead],
    ) -> Option<&ComputedPlan> {
        let same = self.state == st.memo.id
            && fixed.is_none()
            && self.view == view
            && self.changes == changes
            && self.canon_at == canon_at
            && self.heads == heads
            && self.first_heads == first_heads;
        same.then_some(&*self.plan)
    }
}

/// The acts that may answer an item of `kind` (tb-2ZED7); a computed close needs none.
pub fn allowed_acts(kind: PlanKind) -> &'static [PlanAct] {
    match kind {
        PlanKind::Update | PlanKind::Rejustify | PlanKind::Reaffirm => &[PlanAct::Defer],
        PlanKind::Confirm => &[PlanAct::Confirm, PlanAct::Defer],
        PlanKind::UpdateImplementation => &[PlanAct::Done, PlanAct::Defer],
        // D-ME2HD: the author answers a tension item; defer does not answer it
        PlanKind::Tension => &[PlanAct::Confirm, PlanAct::Dismiss],
    }
}

/// The acts that may answer an open item of `kind` on `edge` (D-XDWH6): a neighbor update also
/// takes a reasoned confirm, before defer, which closes it as confirmed with no edit; every
/// other item takes [`allowed_acts`] of its kind.
pub fn allowed_acts_on(kind: PlanKind, edge: &str) -> &'static [PlanAct] {
    match kind {
        PlanKind::Update if edge == NEIGHBOR_EDGE => &[PlanAct::Confirm, PlanAct::Defer],
        _ => allowed_acts(kind),
    }
}

/// The identity of a deleted block (O4): BLAKE3 over [`DELETED_DOMAIN`] and its id. An identity,
/// never a stored object.
pub fn deleted_identity(id: &BlockId) -> Hash {
    let mut bytes = DELETED_DOMAIN.to_vec();
    bytes.extend_from_slice(id.as_str().as_bytes());
    Hash::of(&bytes)
}

/// The refusal of a plan past `n` items: the whole plan, never a cut one.
pub(crate) fn limit_error(n: usize) -> RdyError {
    RdyError::new(
        E_LIMIT,
        format!("change plan exceeds {n} plan items"),
        LIMIT_FIX,
    )
}

/// The two states a plan compares: the canon baseline, the version's final state on it, the
/// blocks the version's applied ops write, and the tensions that involve the version.
pub(crate) struct Sides {
    pub(crate) base: NetState,
    pub(crate) fin: NetState,
    pub(crate) written: BTreeSet<BlockId>,
    pub(crate) tensions: VersionTensions,
}

/// The advisory tensions of a version's tension items (D-ME2HD, D-45RG6, O21), each by id.
/// `open`: the open tensions that involve the version, which the author answers: those of its
/// landing form on its recorded canon, and its in-flight forms (as `pending::queue::open_tensions`
/// reads them) less those that only a landing since its canon gives (the landing form on canon
/// as it is now has them): such a tension is not the version's, and is canon's once it lands.
/// `resolved`: the open canon tensions of its recorded canon on a block it writes that its
/// landing form no longer has (no tension of the same kind on the same blocks): its change
/// resolves them, and each closes as `updated`.
/// `bound`: the tension items a stored proposal version's propose bound an answer to
/// ([`FixedTensions::bound`]), rebuilt from its records, so a later exclusion, landing or status
/// change of the other side never removes one (ruling final F1).
#[derive(Clone, Debug, Default)]
pub(crate) struct VersionTensions {
    pub(crate) open: Vec<Arc<Tension>>,
    pub(crate) resolved: Vec<Arc<Tension>>,
    pub(crate) bound: Vec<PlanCandidate>,
}

/// The tension set a stored proposal version was made with ([`fixed_tensions`]).
#[derive(Clone, Debug, Default)]
pub(crate) struct FixedTensions {
    /// The ids of the tension rows of its stored assessment (O17).
    pub(crate) ids: BTreeSet<Hash>,
    /// The tension item of each row that names a bound answer, rebuilt from the row alone: its
    /// subject the row's id, its cause the row's first block, its cause hash the row's vkey. The
    /// bound answer still answers it when the live tension is gone (ruling final F1).
    pub(crate) bound: Vec<PlanCandidate>,
    /// The rows `bound` comes from, as stored: a fresh assessment keeps each one the live set no
    /// longer lists (`readiness::assessment::Inputs::carried`).
    pub(crate) rows: Vec<rdy_model::assessment::AssessmentTension>,
}

/// The kind and the blocks of `t`: what one tension keeps when only a side's version moves.
pub(crate) fn shape(t: &Tension) -> (crate::tensions::TensionKind, Vec<BlockId>) {
    (t.kind, t.blocks())
}

/// The tensions of the tension items of a version of `view` with changes `changes` (read or
/// not yet written) on canon's head, by id: those [`compute_changes`] reads.
pub(crate) fn tension_set(
    st: &ReadState,
    view: &str,
    changes: &[Change],
) -> Result<Vec<Arc<Tension>>, RdyError> {
    let sides = sides_of(st, changes, st.canon_head())?;
    let ids: Vec<Hash> = changes.iter().map(Change::id).collect();
    let t = version_tensions(
        st,
        view,
        &ids,
        st.canon_head(),
        None,
        &sides.base,
        &sides.written,
    )?;
    let mut all: Vec<Arc<Tension>> = t.open.into_iter().chain(t.resolved).collect();
    all.sort_by_key(|t| t.id);
    Ok(all)
}

/// The [`VersionTensions`] of a version of `view` with changes `changes` on canon `canon_at`,
/// whose ops write `written`, with `base` the canon at `canon_at`. `fixed` is the tension set
/// the version was made with ([`fixed_tensions`]): its in-flight forms are those it lists, so a
/// tension that a later write in another view gives is context only (ruling task-8 F1); `None`
/// reads every in-flight form. Only the changes the store holds are read: a key change not
/// written yet has no tension set of its own. A tension read
/// that fails gives no tension item: the propose reply reports that error as `tensions_error`
/// and never fails on it (cc16), and a landing's own tension check refuses on it before any
/// seal is written.
fn version_tensions(
    st: &ReadState,
    view: &str,
    changes: &[Hash],
    canon_at: Option<Hash>,
    fixed: Option<&FixedTensions>,
    base: &NetState,
    written: &BTreeSet<BlockId>,
) -> Result<VersionTensions, RdyError> {
    let reader = st.reader();
    let mut held = Vec::with_capacity(changes.len());
    for c in changes {
        if reader.has(c)? {
            held.push(*c);
        }
    }
    if held.is_empty() {
        return Ok(VersionTensions::default());
    }
    let ids = fixed.map(|f| &f.ids);
    Ok(tensions_of(st, view, &held, canon_at, ids, base, written).unwrap_or_default())
}

/// The body of [`version_tensions`] for the held changes `held`.
fn tensions_of(
    st: &ReadState,
    view: &str,
    held: &[Hash],
    canon_at: Option<Hash>,
    fixed: Option<&BTreeSet<Hash>>,
    base: &NetState,
    written: &BTreeSet<BlockId>,
) -> Result<VersionTensions, RdyError> {
    let open_advisory = |t: &Tension| {
        t.severity == TensionSeverity::Advisory && st.tension_status(t) == TensionStatus::Open
    };
    let landing = st.landing_tensions_at(view, held, canon_at)?;
    // a landing since the recorded canon: the tensions the landing form has on canon as it is
    let now: BTreeSet<Hash> = if canon_at == st.canon_head() {
        landing.iter().map(|t| t.id).collect()
    } else {
        st.landing_tensions(view, held)?
            .iter()
            .map(|t| t.id)
            .collect()
    };
    let mine = st.tensions_of_changes(held)?;
    let mut seen = BTreeSet::new();
    let mut open: Vec<Arc<Tension>> = landing
        .iter()
        .cloned()
        .chain(mine.into_iter().filter(|t| {
            !judged_on_the_net_change(t.kind)
                && !now.contains(&t.id)
                && fixed.is_none_or(|f| f.contains(&t.id))
        }))
        .filter(|t| seen.insert(t.id) && open_advisory(t))
        .collect();
    open.sort_by_key(|t| t.id);
    // the base form: canon's tensions on a block the version writes, read on its recorded canon
    // (every involved version is that canon's), that its landing form no longer has
    let shapes: BTreeSet<_> = landing.iter().map(|t| shape(t)).collect();
    let mut resolved: Vec<Arc<Tension>> = st
        .canon_tensions()?
        .into_iter()
        .filter(|t| {
            t.involved.iter().any(|i| written.contains(&i.block))
                && t.involved
                    .iter()
                    .all(|i| base.m.version_of(&i.block) == i.version)
                && !shapes.contains(&shape(t))
                && !seen.contains(&t.id)
                && open_advisory(t)
        })
        .collect();
    resolved.sort_by_key(|t| t.id);
    Ok(VersionTensions {
        open,
        resolved,
        bound: vec![],
    })
}

/// One linked checkout: the version's HEAD and the chain's first HEAD, resolved (`None` is an
/// unborn HEAD).
pub(crate) struct CodeSide {
    pub(crate) repo: CodeRepo,
    pub(crate) head: Option<String>,
    pub(crate) first: Option<String>,
}

/// The complete plan items of `changes` (the selected changes of a version of `view`) on canon
/// as of landing `canon_at` (`None`: the empty state), its in-flight tension items those of
/// `fixed` ([`fixed_tensions`]; `None`: every in-flight form, as a view's live plan), with code
/// evidence at `heads` against the
/// chain's `first_heads`. A repo `first_heads` does not name uses its own HEAD as both ends. A
/// pure read: no plan write and no clock; the caller captures the HEADs first. A version that
/// does not apply on its baseline is the merge's refusal; past [`MAX_PLAN_ITEMS`] items,
/// [`limit_error`].
pub(crate) fn compute(
    st: &ReadState,
    view: &str,
    changes: &[Hash],
    canon_at: Option<Hash>,
    fixed: Option<&FixedTensions>,
    heads: &[PlanHead],
    first_heads: &[PlanHead],
) -> Result<ComputedPlan, RdyError> {
    let changes = changes_of(st, changes)?;
    compute_fixed(st, view, &changes, canon_at, fixed, heads, first_heads)
}

/// The tension set stored proposal version `version` was made with (ruling task-8 F1,
/// D-ME2HD): the ids of the tension rows of its stored assessment (O17). After the propose, its
/// change plan (the queue, every approval path, `change_plan{proposal}`, the landing's seal and
/// guard) reads its in-flight tension items from that set, so a tension that a later write in
/// another view gives is context only and a view edit after the proposal changes no readiness
/// (O12). A frozen plan keeps every tension item it was bound with (ruling final F1): each row
/// that names a bound answer gives its item ([`FixedTensions::bound`]), whatever the live tension
/// set holds later. `None` for a version with no stored assessment: it reads every in-flight
/// form.
pub(crate) fn fixed_tensions(
    st: &ReadState,
    version: &Hash,
) -> Result<Option<FixedTensions>, RdyError> {
    let reader = st.reader();
    let Some(a) = reader.assessment_of_proposal(version, st.seq())? else {
        return Ok(None);
    };
    let rows = reader.assessment(&a)?.tensions;
    let (mut bound, mut kept) = (vec![], vec![]);
    for row in &rows {
        let (Some(answer), Some(cause)) = (&row.answer, row.blocks.first()) else {
            continue;
        };
        let subject = row.id.to_string();
        let id = item_hash(cause, &subject, PlanKind::Tension);
        // a row whose answer names another item is no record of this one
        if answer.item != id {
            continue;
        }
        bound.push(PlanCandidate {
            id,
            kind: PlanKind::Tension,
            subject,
            cause: cause.clone(),
            edge: TENSION_EDGE.to_string(),
            subject_hash: None,
            cause_hash: row.vkey,
            close: None,
            stable: false,
        });
        kept.push(row.clone());
    }
    Ok(Some(FixedTensions {
        ids: rows.iter().map(|t| t.id).collect(),
        bound,
        rows: kept,
    }))
}

/// [`compute`] of change values of a version of `view`, read or not yet written: the propose
/// binding computes the candidate with the key change rdy adds before anything is appended.
pub(crate) fn compute_changes(
    st: &ReadState,
    view: &str,
    changes: &[Change],
    canon_at: Option<Hash>,
    heads: &[PlanHead],
    first_heads: &[PlanHead],
) -> Result<ComputedPlan, RdyError> {
    compute_fixed(st, view, changes, canon_at, None, heads, first_heads)
}

/// [`compute_changes`] of a version made with the tension set `fixed` (see [`compute`]).
fn compute_fixed(
    st: &ReadState,
    view: &str,
    changes: &[Change],
    canon_at: Option<Hash>,
    fixed: Option<&FixedTensions>,
    heads: &[PlanHead],
    first_heads: &[PlanHead],
) -> Result<ComputedPlan, RdyError> {
    PLAN_COMPUTES.with(|n| n.set(n.get() + 1));
    let mut sides = sides_of(st, changes, canon_at)?;
    let ids: Vec<Hash> = changes.iter().map(Change::id).collect();
    sides.tensions =
        version_tensions(st, view, &ids, canon_at, fixed, &sides.base, &sides.written)?;
    sides.tensions.bound = fixed.map(|f| f.bound.clone()).unwrap_or_default();
    let code = code_sides(st, heads, first_heads)?;
    compute_in(st, &sides, code.as_deref(), MAX_PLAN_ITEMS)
}

thread_local! {
    /// This thread's plan computes (see `plan_computes_for_tests`).
    static PLAN_COMPUTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Tests only: this thread's plan computes so far (each run of [`compute`] or
/// [`compute_changes`]). A test reads the difference over a call.
#[doc(hidden)]
pub fn plan_computes_for_tests() -> u64 {
    PLAN_COMPUTES.with(std::cell::Cell::get)
}

/// The baseline of `canon_at` and `changes` applied on it. On canon's head the gate's own
/// prospective state; on an earlier landing the same merge, onto that landing's state.
fn sides_of(st: &ReadState, changes: &[Change], canon_at: Option<Hash>) -> Result<Sides, RdyError> {
    let base = match canon_at {
        None => {
            let m = Arc::new(Materialized::default());
            NetState {
                g: Arc::new(Graph::build_with(
                    m.iter(),
                    Arc::clone(st.reader().tracking()),
                )),
                names: Arc::new(Lexicon::build(st.pack(), m.iter())),
                m,
            }
        }
        Some(h) => {
            let scope = if Some(h) == st.canon_head() {
                Scope::Canon
            } else {
                Scope::At(h)
            };
            NetState {
                m: st.materialized(&scope)?,
                g: st.graph(&scope)?,
                names: st.lexicon(&scope)?,
            }
        }
    };
    // a conflict with canon is one refusal on both branches: a plan read is no write, so it never
    // gives the write's E_STALE_BASE (ruling task-15 F3)
    let refuse = |ids: Vec<String>| -> Result<(), RdyError> {
        if ids.is_empty() {
            return Ok(());
        }
        Err(RdyError::new(
            E_CONFLICT_UNRESOLVED,
            conflict_message(&ids),
            CONFLICT_FIX,
        ))
    };
    let conflicted = |canon_at: Option<Hash>| -> Result<Vec<String>, RdyError> {
        let reader = st.reader();
        let merged = reader.merge_onto(canon_at, &reader.state_of(canon_at)?, changes)?;
        Ok(merged
            .conflicts
            .iter()
            .map(|c| c.block.to_string())
            .collect())
    };
    let (m, ops) = if canon_at == st.canon_head() {
        let (next, applied) = match prospective(st, changes, None) {
            Ok(x) => x,
            // the merge's conflict refusals (`merge_checked`) name one block: the refusal names
            // every conflicted one, as the merge branch does
            Err(e) if [E_STALE_BASE, E_ALREADY_EXISTS].contains(&e.code) => {
                refuse(conflicted(canon_at)?)?;
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        (next, applied_ops(changes, &applied))
    } else {
        let reader = st.reader();
        let merged = reader.merge_onto(canon_at, &reader.state_of(canon_at)?, changes)?;
        refuse(
            merged
                .conflicts
                .iter()
                .map(|c| c.block.to_string())
                .collect(),
        )?;
        let applied: Vec<usize> = merged
            .order
            .iter()
            .filter_map(|h| changes.iter().position(|c| c.id() == *h))
            .collect();
        let ops = applied_ops(changes, &applied);
        (base.m.with(&ops), ops)
    };
    let written: BTreeSet<BlockId> = ops.iter().map(|o| o.block_id().clone()).collect();
    let old = || written.iter().filter_map(|id| base.m.get(id));
    let new = || written.iter().filter_map(|id| m.get(id));
    let (g, names) = (
        base.g.with_changes(old(), new()),
        base.names.with_changes(old(), new()),
    );
    let fin = NetState {
        m: Arc::new(m),
        g: Arc::new(g),
        names: Arc::new(names),
    };
    Ok(Sides {
        base,
        fin,
        written,
        tensions: VersionTensions::default(),
    })
}

/// The linked checkouts `heads` names, each with its first HEAD; `None` when none is linked, or
/// when `st` reads no files (an explicit candidate's state links no checkout).
fn code_sides(
    st: &ReadState,
    heads: &[PlanHead],
    first_heads: &[PlanHead],
) -> Result<Option<Vec<CodeSide>>, RdyError> {
    if heads.is_empty() || !st.reads_files() {
        return Ok(None);
    }
    let repos = code_repos(st.root())?;
    let sides: Vec<CodeSide> = heads
        .iter()
        .filter_map(|h| {
            let repo = repos.iter().find(|r| r.configured == h.repo)?;
            let first = match first_heads.iter().find(|f| f.repo == h.repo) {
                Some(f) => f.head.clone(),
                None => h.head.clone(),
            };
            Some(CodeSide {
                repo: repo.clone(),
                head: h.head.clone(),
                first,
            })
        })
        .collect();
    Ok((!sides.is_empty()).then_some(sides))
}

/// What the version's decisions do (their final versions among the changed blocks).
#[derive(Default)]
struct Lineage {
    /// The targets fully superseded or revoked.
    retired: BTreeSet<BlockId>,
    /// The targets superseded in part.
    partial: BTreeSet<BlockId>,
    /// The targets refined (not by refines a full supersede copied).
    refined: BTreeSet<BlockId>,
    /// The decisions that supersede, revoke or refine.
    deciders: BTreeSet<BlockId>,
    /// (decision, target, link) for each refine and part supersede, sorted (FW-LP6).
    reach: Vec<(BlockId, BlockId, &'static str)>,
}

impl Lineage {
    fn of(base: &NetState, fin: &NetState, touched: &BTreeSet<BlockId>) -> Lineage {
        let mut out = Lineage::default();
        for b in touched.iter().filter_map(|id| fin.m.get(id)) {
            if b.block_type != DECISION {
                continue;
            }
            // repo links: an upstream adoption the version records retires its decision wholly
            if crate::consequence::newly_adopted(base.m.get(&b.id), Some(b)).is_some() {
                out.retired.insert(b.id.clone());
            }
            let links = |name: &str| b.links.get(name).into_iter().flatten();
            for l in links(SUPERSEDES) {
                out.deciders.insert(b.id.clone());
                match l.part {
                    None => {
                        out.retired.insert(l.target.clone());
                    }
                    Some(_) => {
                        out.partial.insert(l.target.clone());
                        out.reach.push((b.id.clone(), l.target.clone(), SUPERSEDES));
                    }
                }
            }
            for l in links(REVOKES) {
                out.deciders.insert(b.id.clone());
                out.retired.insert(l.target.clone());
            }
            if !refines_copied(&fin.g, &b.id) {
                for l in links(REFINES) {
                    out.deciders.insert(b.id.clone());
                    out.refined.insert(l.target.clone());
                    out.reach.push((b.id.clone(), l.target.clone(), REFINES));
                }
            }
        }
        out.reach.sort();
        out
    }
}

/// `b`'s content as a stale-code cause reads it: its content hash under `t` with its place
/// (parent and order) left out, so a move alone changes nothing (p-E9MA3).
fn code_content(b: &Block, t: &Tracking) -> Hash {
    let mut c = b.clone();
    c.parent = None;
    c.order = String::new();
    c.content_hash_with(t)
}

/// `b`'s `reaffirmed` value for one target, as stored (`None` without one).
fn reaffirmed_for<'b>(b: &'b Block, target: &BlockId) -> Option<&'b FieldValue> {
    match b.fields.get(REAFFIRMED)? {
        FieldValue::Map(m) => m.get(target.as_str()),
        _ => None,
    }
}

/// Adds `c` to `items` once per item id: a repeat keeps the least edge by
/// [`edge_precedence`] (a declared edge before `neighbor`, then by name), and is closed only
/// when both are (a reach and an edge to the same cause agree). A new item past `limit` is the
/// whole plan's refusal.
fn admit(
    items: &mut BTreeMap<Hash, PlanCandidate>,
    c: PlanCandidate,
    limit: usize,
) -> Result<(), RdyError> {
    if let Some(had) = items.get_mut(&c.id) {
        if edge_precedence(&c.edge) < edge_precedence(&had.edge) {
            had.edge = c.edge;
        }
        had.close = had.close.and(c.close);
        return Ok(());
    }
    if items.len() >= limit {
        return Err(limit_error(limit));
    }
    items.insert(c.id, c);
    Ok(())
}

/// The order in which one item's edges win (TASK-978 O3): a declared relation wins over
/// `neighbor` even where the names sort the other way, then the least name.
fn edge_precedence(edge: &str) -> (bool, &str) {
    (edge == NEIGHBOR_EDGE, edge)
}

/// What the closes of one plan read: both states, the changed blocks and, built on first use,
/// the final graph as the landing leaves it (the version's proposed decisions accepted), which
/// decides a retirement and a re-affirmation against one.
struct Closes<'a> {
    sides: &'a Sides,
    t: Arc<Tracking>,
    touched: &'a BTreeSet<BlockId>,
    landed: OnceCell<Graph>,
}

impl Closes<'_> {
    fn hash(&self, b: &Block) -> Hash {
        b.content_hash_with(&self.t)
    }

    /// The final graph with each proposed decision the version changes accepted, as its landing
    /// accepts it.
    fn landed(&self) -> &Graph {
        self.landed.get_or_init(|| {
            let fin = &self.sides.fin;
            let proposed: Vec<&Block> = self
                .touched
                .iter()
                .filter_map(|id| fin.m.get(id))
                .filter(|b| b.block_type == DECISION && b.field_str("status") == Some("proposed"))
                .collect();
            let accepted: Vec<Block> = proposed
                .iter()
                .map(|b| {
                    let mut a = (*b).clone();
                    a.fields
                        .insert("status".into(), FieldValue::Str("accepted".into()));
                    a
                })
                .collect();
            fin.g.with_changes(proposed, accepted.iter())
        })
    }

    /// The close of an item of `kind` on pair `p`, before any answer (tb-2ZED7). A subject the
    /// version deletes closes first, as updated, whatever the kind: deleting it is the
    /// version's own change to it, so it needs no answer (D-4JMPH, O4).
    fn close(&self, kind: PlanKind, p: &PlanPair) -> Option<PlanOutcome> {
        let before = self.sides.base.m.get(&p.subject);
        let Some(after) = self.sides.fin.m.get(&p.subject) else {
            return Some(PlanOutcome::Updated);
        };
        match kind {
            // a tension item is no pair: its close is [`tension_close`]
            PlanKind::Tension => None,
            // the subject's content changed, or it is new
            PlanKind::Update => match before {
                None => Some(PlanOutcome::Updated),
                Some(a) => (self.hash(a) != self.hash(after)).then_some(PlanOutcome::Updated),
            },
            // no link and no reference to the retired cause is left
            PlanKind::Rejustify => {
                (!edges_of(after).iter().any(|e| e.to == p.cause)).then_some(PlanOutcome::Relinked)
            }
            // a retirement of the subject wins; else its metadata or pin cleared the cause
            PlanKind::Reaffirm => {
                let landed = self.landed();
                if matches!(
                    landed.status(&p.subject),
                    Some(DerivedStatus::Superseded { .. } | DerivedStatus::Revoked { .. })
                ) {
                    return Some(PlanOutcome::Retired);
                }
                let moved = before.map(|b| b.pins.get(&p.cause)) != Some(after.pins.get(&p.cause))
                    || before.and_then(|b| reaffirmed_for(b, &p.cause))
                        != reaffirmed_for(after, &p.cause);
                let cleared = !landed
                    .suspects_of(&p.subject)
                    .iter()
                    .any(|s| s.target == p.cause);
                (moved && cleared).then_some(PlanOutcome::Reaffirmed)
            }
            // a suspect on the cause that a repin alone cleared: never for a reach or a
            // neighbour, which has no suspect, nor for a rewrite
            PlanKind::Confirm => {
                let before = before?;
                let repinned = !p.reach
                    && p.prior_suspect
                    && !p.suspect
                    && self.hash(before) == self.hash(after)
                    && before.pins.get(&p.cause) != after.pins.get(&p.cause);
                repinned.then_some(PlanOutcome::Repinned)
            }
            PlanKind::UpdateImplementation => None,
        }
    }
}

/// The tension item of `tension` with the close `close` (O5); `None` for a tension that
/// involves no block.
pub(crate) fn tension_candidate(
    tension: &Tension,
    close: Option<PlanOutcome>,
) -> Option<PlanCandidate> {
    let cause = tension.blocks().into_iter().next()?;
    let subject = tension.id.to_string();
    Some(PlanCandidate {
        id: item_hash(&cause, &subject, PlanKind::Tension),
        kind: PlanKind::Tension,
        subject,
        cause,
        edge: TENSION_EDGE.to_string(),
        subject_hash: None,
        cause_hash: tension.vkey,
        close,
        stable: false,
    })
}

/// The kind of a judged pair: its follow-up, and a confirm on a retired cause is a rejustify. An
/// accepted decision's confirm (D-ATBP6: reached with no suspect on the cause) is a confirm item,
/// as a frozen decision cannot relink; a `reaffirm` comes only from a suspect, so the reaffirm
/// op closes every reaffirm item.
fn kind_of(p: &PlanPair) -> Option<PlanKind> {
    Some(match p.follow {
        FollowUp::Update => PlanKind::Update,
        FollowUp::Reaffirm => PlanKind::Reaffirm,
        FollowUp::Confirm if p.retired && !p.reached_decision => PlanKind::Rejustify,
        FollowUp::Confirm => PlanKind::Confirm,
        FollowUp::Resolve => return None,
    })
}

/// [`compute`] on states already read: the plan of `sides` with code evidence from `code`
/// (`None`: no linked repo), refused past `limit` items.
pub(crate) fn compute_in(
    st: &ReadState,
    sides: &Sides,
    code: Option<&[CodeSide]>,
    limit: usize,
) -> Result<ComputedPlan, RdyError> {
    let (base, fin) = (&sides.base, &sides.fin);
    let t = Arc::clone(fin.g.tracking());
    // D-NJ2SP: the net change, by content (pins, derived fields and engine metadata excluded);
    // and an upstream adoption the version records, which retires its decision (repo links)
    let touched: BTreeSet<BlockId> = sides
        .written
        .iter()
        .filter(|id| match (base.m.get(id), fin.m.get(id)) {
            (None, None) => false,
            (Some(a), Some(b)) => {
                a.content_hash_with(&t) != b.content_hash_with(&t)
                    || crate::consequence::newly_adopted(Some(a), Some(b)).is_some()
            }
            _ => true,
        })
        .cloned()
        .collect();
    let lineage = Lineage::of(base, fin, &touched);
    let closes = Closes {
        sides,
        t: Arc::clone(&t),
        touched: &touched,
        landed: OnceCell::new(),
    };
    // each block hashed once: one cause can have thousands of neighbor items
    let mut hashes: HashMap<BlockId, Hash> = HashMap::new();
    let mut hash_or_deleted = |id: &BlockId| {
        if let Some(h) = hashes.get(id) {
            return *h;
        }
        let h = fin
            .m
            .get(id)
            .map(|b| b.content_hash_with(&t))
            .unwrap_or_else(|| deleted_identity(id));
        hashes.insert(id.clone(), h);
        h
    };
    // D-FQ7AK: the subject's lifecycle as the version leaves it; a deleted one's as canon has it
    let stable_of = |id: &BlockId| match fin.m.get(id) {
        Some(_) => effective_stable(&fin.m, Some(id)),
        None => effective_stable(&base.m, Some(id)),
    };
    let mut items: BTreeMap<Hash, PlanCandidate> = BTreeMap::new();
    // the decisions whose re-affirm item the version closes as re-affirmed: they re-affirm, for
    // the code closes as for the document
    let mut reaffirmed: BTreeSet<BlockId> = BTreeSet::new();
    // each pair is filtered, deduplicated and admitted as it is judged, so the first one past
    // the bound stops the walk
    st.plan_pairs(base, fin, &touched, &lineage.reach, |p| {
        let Some(kind) = kind_of(&p) else {
            return Ok(());
        };
        // a link the version wrote to a block it changed, with no suspect: written against the
        // final state, it owes nothing (D-NJ2SP). A reach is no such link: it always needs a
        // reasoned confirm (p-0HXT0), and a neighbor needs no link at all (D-YXBXH)
        if kind == PlanKind::Confirm && !p.reach && !p.in_base && !p.suspect && !p.neighbor {
            return Ok(());
        }
        let close = closes.close(kind, &p);
        if kind == PlanKind::Reaffirm && close == Some(PlanOutcome::Reaffirmed) {
            reaffirmed.insert(p.subject.clone());
        }
        let subject = p.subject.to_string();
        admit(
            &mut items,
            PlanCandidate {
                id: item_hash(&p.cause, &subject, kind),
                kind,
                close,
                subject_hash: Some(hash_or_deleted(&p.subject)),
                cause_hash: hash_or_deleted(&p.cause),
                stable: stable_of(&p.subject),
                subject,
                cause: p.cause,
                edge: p.edge,
            },
            limit,
        )
    })?;
    // D-YAY1G: the as-built confirm items, from the built delta beside the content one
    as_built_items(
        st,
        sides,
        &touched,
        &t,
        &mut hash_or_deleted,
        &stable_of,
        &mut items,
        limit,
    )?;
    // O5: a tension item's subject is the tension's id, its cause the tension's first involved
    // block, and an answer keeps the tension's vkey, so it lapses when the tension changes. An
    // open one waits for the author's answer (D-45RG6); one the version resolves is updated.
    let open = sides.tensions.open.iter().map(|t| (t, None));
    let resolved = sides
        .tensions
        .resolved
        .iter()
        .map(|t| (t, Some(PlanOutcome::Updated)));
    for (tension, close) in open.chain(resolved) {
        let Some(c) = tension_candidate(tension, close) else {
            continue;
        };
        admit(&mut items, c, limit)?;
    }
    // ruling final F1: a bound item the live set no longer gives stays, open until its bound
    // answer closes it; one the live set gives keeps the live item and its close
    for c in &sides.tensions.bound {
        if !items.contains_key(&c.id) {
            admit(&mut items, c.clone(), limit)?;
        }
    }
    let (code_files, code_unavailable) = match code {
        None => (0, true),
        Some(code) => (
            code_items(
                sides,
                &t,
                &touched,
                &lineage,
                &reaffirmed,
                code,
                &mut items,
                limit,
            )?,
            false,
        ),
    };
    let acknowledged = acknowledged(sides);
    let decisions: BTreeSet<BlockId> = created_decisions(sides)
        .chain(lineage.retired.iter().cloned())
        .chain(lineage.partial.iter().cloned())
        .chain(lineage.refined.iter().cloned())
        .chain(acknowledged.iter().cloned())
        .chain(reaffirmed.iter().cloned())
        .collect();
    let mut tensions: Vec<Arc<Tension>> = sides
        .tensions
        .open
        .iter()
        .chain(&sides.tensions.resolved)
        .cloned()
        .collect();
    tensions.sort_by_key(|t| t.id);
    Ok(ComputedPlan {
        items: items.into_values().collect(),
        code_files,
        code_unavailable,
        decisions: decisions.into_iter().collect(),
        reaffirms: !acknowledged.is_empty() || !reaffirmed.is_empty(),
        tensions,
    })
}

/// The stored `built` of decision `b` as authored: `None` when absent, not a string, or the
/// version's content was removed.
fn built_raw(b: &Block) -> Option<&str> {
    if b.is_redacted() {
        return None;
    }
    match b.fields.get(BUILT_FIELD)? {
        FieldValue::Str(text) => Some(text),
        _ => None,
    }
}

/// The cause hash of an as-built item whose cause is a decision (D-YAY1G): BLAKE3 of
/// [`BUILT_CONFIRM_DOMAIN`], the 32 raw bytes of the decision's content hash `content`, and its
/// stored `built`: byte 0 when absent, else byte 1, the u32 little-endian UTF-8 byte length and
/// the exact string. A second `built` edit, even to an equal version spelled another way, gives
/// another hash; an edit of a tracking field other than `built` gives the same one. A string
/// past the length a u32 counts has no stored form, so it hashes as absent.
pub fn built_cause_hash(content: &Hash, built: Option<&str>) -> Hash {
    let mut bytes = BUILT_CONFIRM_DOMAIN.to_vec();
    bytes.extend_from_slice(&content.0);
    match built.and_then(|b| u32::try_from(b.len()).ok().map(|n| (b, n))) {
        None => bytes.push(0),
        Some((b, n)) => {
            bytes.push(1);
            bytes.extend_from_slice(&n.to_le_bytes());
            bytes.extend_from_slice(b.as_bytes());
        }
    }
    Hash::of(&bytes)
}

/// The decisions whose stored `built` the version changes: in both states, a decision in both,
/// with another stored string (or one added or removed). A new or a deleted decision is none.
fn built_changed(sides: &Sides) -> BTreeSet<BlockId> {
    let (base, fin) = (&sides.base, &sides.fin);
    sides
        .written
        .iter()
        .filter(|id| match (base.m.get(id), fin.m.get(id)) {
            (Some(a), Some(b)) => {
                a.block_type == DECISION && b.block_type == DECISION && built_raw(a) != built_raw(b)
            }
            _ => false,
        })
        .cloned()
        .collect()
}

/// The direct `decided_by` and `implements` targets of `b`, each once.
fn direct_decisions(b: &Block) -> BTreeSet<BlockId> {
    [DECIDED_BY, IMPLEMENTS]
        .iter()
        .flat_map(|k| b.links.get(*k).into_iter().flatten())
        .map(|l| l.target.clone())
        .collect()
}

/// D-YAY1G: the as-built confirm items of a version, from the built delta beside the content
/// one. A block whose override disagrees with its decisions after the version (the warning's
/// rule) gets one item for each cause the version gives it: the block itself when the version
/// changes it, the block that holds its override when the version changes that one, and each
/// decision it cites directly whose `built` the version changes. The item's subject is the
/// override's holder (the nearest section or doc with `planned: true` for an inherited one), so
/// the children of one holder with one cause share one item. It is open: a reasoned confirm or
/// a defer answers it, and no repin closes it. A block whose override disagreed before the
/// version and agrees after (the version removed the override, the citation or the mismatch,
/// or deleted the block) gets the same items, closed as `updated`. Entity reach, neighbors and
/// code never give one. Each item is admitted to `items` as it is made ([`admit_built`]), so
/// the first one past `limit` stops the walk.
#[allow(clippy::too_many_arguments)]
fn as_built_items(
    st: &ReadState,
    sides: &Sides,
    touched: &BTreeSet<BlockId>,
    t: &Tracking,
    subject_hash: &mut dyn FnMut(&BlockId) -> Hash,
    stable_of: &dyn Fn(&BlockId) -> bool,
    items: &mut BTreeMap<Hash, PlanCandidate>,
    limit: usize,
) -> Result<(), RdyError> {
    let (base, fin) = (&sides.base, &sides.fin);
    let changed = built_changed(sides);
    let trigger: BTreeSet<BlockId> = touched.iter().chain(&changed).cloned().collect();
    if trigger.is_empty() {
        return Ok(());
    }
    let candidates: BTreeSet<BlockId> = affected(&fin.m, &fin.g, &trigger)
        .into_iter()
        .chain(affected(&base.m, &base.g, &trigger))
        .collect();
    let (rf, rb) = (
        Resolver::new(st.pack(), &fin.m),
        Resolver::new(st.pack(), &base.m),
    );
    for x in &candidates {
        let after = rf.status(x).filter(AsBuilt::mismatch);
        let before = rb.status(x).filter(AsBuilt::mismatch);
        // after the version first, so an open item merges over a closed one of the same id
        for (s, m, close) in [
            (after, &fin.m, None),
            (before, &base.m, Some(PlanOutcome::Updated)),
        ] {
            let Some(s) = s else { continue };
            let Some(holder) = s.owner.and_then(|o| BlockId::parse(&o.block).ok()) else {
                continue;
            };
            let mut causes: Vec<BlockId> = vec![];
            if touched.contains(x) {
                causes.push(x.clone());
            }
            if holder != *x && touched.contains(&holder) {
                causes.push(holder.clone());
            }
            if let Some(b) = m.get(x) {
                causes.extend(
                    direct_decisions(b)
                        .into_iter()
                        .filter(|d| changed.contains(d)),
                );
            }
            let subject = holder.to_string();
            for cause in causes {
                let cause_hash = match fin.m.get(&cause) {
                    Some(d) if changed.contains(&cause) => {
                        built_cause_hash(&d.content_hash_with(t), built_raw(d))
                    }
                    _ => subject_hash(&cause),
                };
                let c = PlanCandidate {
                    id: item_hash(&cause, &subject, PlanKind::Confirm),
                    kind: PlanKind::Confirm,
                    subject: subject.clone(),
                    cause,
                    edge: BUILT_EDGE.to_string(),
                    subject_hash: Some(subject_hash(&holder)),
                    cause_hash,
                    close,
                    stable: stable_of(&holder),
                };
                admit_built(items, c, limit)?;
            }
        }
    }
    Ok(())
}

/// Adds the as-built item `c` (D-YAY1G): a new one as [`admit`] does; over an item of the same
/// id (a normal confirm, or another as-built one) it keeps one item with edge `built` and the
/// stricter freshness, the cause hash that binds the decision's `built` too, and it is closed
/// only when both are.
fn admit_built(
    items: &mut BTreeMap<Hash, PlanCandidate>,
    c: PlanCandidate,
    limit: usize,
) -> Result<(), RdyError> {
    if let Some(had) = items.get_mut(&c.id) {
        had.edge = BUILT_EDGE.to_string();
        had.cause_hash = c.cause_hash;
        had.close = had.close.and(c.close);
        return Ok(());
    }
    admit(items, c, limit)
}

/// The decisions the version creates: written, absent from the baseline, a decision after.
fn created_decisions(sides: &Sides) -> impl Iterator<Item = BlockId> + '_ {
    let (base, fin) = (&sides.base, &sides.fin);
    sides
        .written
        .iter()
        .filter(|id| {
            base.m.get(id).is_none() && fin.m.get(id).is_some_and(|b| b.block_type == DECISION)
        })
        .cloned()
}

/// The decisions the version re-affirms by metadata: their `reaffirmed` field changes, or the
/// pin of a cause it records moves (a repeated re-affirmation with the same reason writes the
/// same entry and moves only the pin; [`reaffirmed_causes`], the queue's rule too).
fn acknowledged(sides: &Sides) -> BTreeSet<BlockId> {
    let (base, fin) = (&sides.base, &sides.fin);
    sides
        .written
        .iter()
        .filter(|id| match (base.m.get(id), fin.m.get(id)) {
            (Some(a), Some(b)) => {
                b.block_type == DECISION
                    && (a.fields.get(REAFFIRMED) != b.fields.get(REAFFIRMED)
                        || !reaffirmed_causes(Some(a), b).is_empty())
            }
            _ => false,
        })
        .cloned()
        .collect()
}

/// D-ERKCP: one `update_implementation` item per stale-code cause and file anchored to it at
/// each checkout's HEAD; the distinct (repo, path) pairs they name. A cause is a baseline block
/// whose content (place left out) the version changes or that it deletes, and each decision it
/// supersedes (whole or in part) or revokes. An item closes on a commit after the first HEAD
/// that touched the file and cites the cause, or a decision the version creates, refines,
/// supersedes or revokes with, or re-affirms. A decision re-affirms when its `reaffirmed`
/// metadata changes, or when the version closes one of its re-affirm items as re-affirmed
/// (`reaffirmed`: a repeated re-affirmation moves only the pin).
#[allow(clippy::too_many_arguments)]
fn code_items(
    sides: &Sides,
    t: &Tracking,
    touched: &BTreeSet<BlockId>,
    lineage: &Lineage,
    reaffirmed: &BTreeSet<BlockId>,
    code: &[CodeSide],
    items: &mut BTreeMap<Hash, PlanCandidate>,
    limit: usize,
) -> Result<usize, RdyError> {
    let (base, fin) = (&sides.base, &sides.fin);
    let mut causes: BTreeSet<BlockId> = touched
        .iter()
        .filter(|id| match (base.m.get(id), fin.m.get(id)) {
            (Some(a), Some(b)) => code_content(a, t) != code_content(b, t),
            (Some(_), None) => true,
            (None, _) => false,
        })
        .cloned()
        .collect();
    causes.extend(
        lineage
            .retired
            .iter()
            .chain(&lineage.partial)
            .filter(|id| base.m.get(id).is_some())
            .cloned(),
    );
    let version_decisions: BTreeSet<BlockId> = created_decisions(sides)
        .chain(lineage.refined.iter().cloned())
        .chain(lineage.deciders.iter().cloned())
        .chain(acknowledged(sides))
        .chain(reaffirmed.iter().cloned())
        .collect();
    let cause_hash = |id: &BlockId| {
        fin.m
            .get(id)
            .map(|b| b.content_hash_with(t))
            .unwrap_or_else(|| deleted_identity(id))
    };
    let mut files: BTreeSet<(String, String)> = BTreeSet::new();
    for side in code {
        let evidence = code_evidence::at(&side.repo, side.head.as_deref())?;
        for cause in &causes {
            let only = BTreeSet::from([cause.clone()]);
            for path in anchored_files(&base.m, cause, &evidence) {
                // the cause read as it stood (a deleted one is gone after), the version's
                // decisions as they stand after
                let closed = later_touch(&evidence, side.first.as_deref(), &path, &only, &base.m)?
                    || later_touch(
                        &evidence,
                        side.first.as_deref(),
                        &path,
                        &version_decisions,
                        &fin.m,
                    )?;
                let subject = format!("{}:{}", evidence.repo, path);
                files.insert((evidence.repo.clone(), path));
                admit(
                    items,
                    PlanCandidate {
                        id: item_hash(cause, &subject, PlanKind::UpdateImplementation),
                        kind: PlanKind::UpdateImplementation,
                        subject,
                        cause: cause.clone(),
                        edge: CODE_EDGE.to_string(),
                        subject_hash: None,
                        cause_hash: cause_hash(cause),
                        close: closed.then_some(PlanOutcome::Committed),
                        stable: false,
                    },
                    limit,
                )?;
            }
        }
    }
    Ok(files.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consequence::REAFFIRM_FIX;
    use crate::{E_LIMIT, Rdy, Session, WriteRequest, WriteResult, parse_ops};
    use rdy_model::engine_fields::{self, Against, Reaffirmation};
    use rdy_model::plan::{PlanAct, PlanKind, PlanOutcome, item_hash};
    use rdy_model::{FieldValue, Link, Op, Role, Tracking};
    use serde_json::{Value, json};
    use std::path::Path;
    use std::process::Command;

    const DOC: &str = "d-AAAAA";
    const SEC: &str = "s-AAAAA";
    const A: &str = "c-AAAAA";
    const B: &str = "c-BBBBB";
    const C: &str = "c-CCCCC";
    const P: &str = "c-PPPPP";
    const Q: &str = "c-QQQQQ";
    const R: &str = "c-RRRRR";
    const G: &str = "c-GGGGG";
    const N: &str = "c-NNNNN";
    const D1: &str = "D-11111";
    const D2: &str = "D-22222";
    const D3: &str = "D-33333";
    const S: &str = "D-SSSSS";
    const S2: &str = "D-SSSS2";
    const T: &str = "D-TTTTT";
    const T2: &str = "D-TTTT2";

    fn id(s: &str) -> BlockId {
        BlockId::parse(s).unwrap()
    }

    fn block(i: &str, ty: &str, parent: Option<&str>, body: &str) -> Block {
        Block {
            id: id(i),
            block_type: ty.to_string(),
            parent: parent.map(id),
            order: "a0".to_string(),
            fields: BTreeMap::new(),
            body: body.to_string(),
            links: BTreeMap::new(),
            pins: BTreeMap::new(),
            foreign: Default::default(),
            read_identity: None,
        }
    }

    fn field(mut b: Block, name: &str, v: FieldValue) -> Block {
        b.fields.insert(name.to_string(), v);
        b
    }

    fn text(b: Block, name: &str, v: &str) -> Block {
        field(b, name, FieldValue::Str(v.to_string()))
    }

    /// The doc and the section every fixture block sits in.
    fn frame() -> Vec<Block> {
        vec![
            text(
                text(block(DOC, "doc", None, ""), "title", "Spec"),
                "doc_type",
                "overview",
            ),
            text(block(SEC, "section", Some(DOC), ""), "title", "Rules"),
        ]
    }

    fn claim(i: &str, body: &str) -> Block {
        block(i, "claim", Some(SEC), body)
    }

    fn decision(i: &str, statement: &str, status: &str) -> Block {
        text(
            text(block(i, "decision", Some(SEC), ""), "statement", statement),
            "status",
            status,
        )
    }

    fn link(mut b: Block, name: &str, target: &str, part: Option<&str>) -> Block {
        b.links.entry(name.to_string()).or_default().push(Link {
            target: id(target),
            part: part.map(str::to_string),
        });
        b
    }

    fn unlink(mut b: Block, name: &str) -> Block {
        b.links.remove(name);
        b
    }

    /// `b` pinned to `target`'s content (no tracking fields).
    fn pin(mut b: Block, target: &Block) -> Block {
        b.pins.insert(
            target.id.clone(),
            target.content_hash_with(&Tracking::default()),
        );
        b
    }

    fn reaffirmed(b: Block, target: &str, against: Against) -> Block {
        let mut m = BTreeMap::new();
        m.insert(
            id(target),
            Reaffirmation {
                against,
                reason: "it still holds".to_string(),
            },
        );
        field(
            b,
            engine_fields::REAFFIRMED,
            engine_fields::encode_reaffirmed(&m),
        )
    }

    fn project() -> (tempfile::TempDir, Rdy) {
        let dir = tempfile::tempdir().unwrap();
        let r = Rdy::init(dir.path(), "rdy-standard").unwrap();
        (dir, r)
    }

    fn state(st: &ReadState, t: &Arc<Tracking>, blocks: &[Block]) -> NetState {
        let ops: Vec<Op> = blocks
            .iter()
            .cloned()
            .map(|block| Op::Create { block })
            .collect();
        let m = Materialized::default().with(&ops);
        NetState {
            g: Arc::new(Graph::build_with(m.iter(), Arc::clone(t))),
            names: Arc::new(Lexicon::build(st.pack(), m.iter())),
            m: Arc::new(m),
        }
    }

    /// The two states of a hand-built version: `base` and `fin` hold the frame too; the written
    /// blocks are those whose version differs.
    fn sides_with(st: &ReadState, t: Tracking, base: &[Block], fin: &[Block]) -> Sides {
        let t = Arc::new(t);
        let (mut b, mut f) = (frame(), frame());
        b.extend(base.iter().cloned());
        f.extend(fin.iter().cloned());
        let (base, fin) = (state(st, &t, &b), state(st, &t, &f));
        let written = base
            .m
            .iter()
            .chain(fin.m.iter())
            .map(|x| x.id.clone())
            .filter(|i| base.m.version_of(i) != fin.m.version_of(i))
            .collect();
        Sides {
            base,
            fin,
            written,
            tensions: VersionTensions::default(),
        }
    }

    fn sides(st: &ReadState, base: &[Block], fin: &[Block]) -> Sides {
        sides_with(st, Tracking::default(), base, fin)
    }

    fn plan(st: &ReadState, base: &[Block], fin: &[Block]) -> ComputedPlan {
        compute_in(st, &sides(st, base, fin), None, MAX_PLAN_ITEMS).unwrap()
    }

    /// The items as (cause, subject, kind, close), in item order.
    fn rows(p: &ComputedPlan) -> Vec<(String, String, PlanKind, Option<PlanOutcome>)> {
        p.items
            .iter()
            .map(|i| (i.cause.to_string(), i.subject.clone(), i.kind, i.close))
            .collect()
    }

    fn find<'a>(
        p: &'a ComputedPlan,
        cause: &str,
        subject: &str,
        kind: PlanKind,
    ) -> &'a PlanCandidate {
        p.items
            .iter()
            .find(|i| i.cause.as_str() == cause && i.subject == subject && i.kind == kind)
            .unwrap_or_else(|| panic!("no {kind:?} item ({cause}, {subject}): {:#?}", rows(p)))
    }

    fn close_of(
        p: &ComputedPlan,
        cause: &str,
        subject: &str,
        kind: PlanKind,
    ) -> Option<PlanOutcome> {
        find(p, cause, subject, kind).close
    }

    fn doc_items(p: &ComputedPlan) -> Vec<(String, String, PlanKind, Option<PlanOutcome>)> {
        rows(p)
            .into_iter()
            .filter(|r| r.2 != PlanKind::UpdateImplementation)
            .collect()
    }

    // ---- git ----

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=qa",
                "-c",
                "user.email=qa",
                "-c",
                "commit.gpgsign=false",
                "-c",
                &format!(
                    "core.hooksPath={}",
                    crate::code_index::empty_hooks_dir().display()
                ),
            ])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A fresh checkout at `dir`.
    fn git_init(dir: &Path) {
        git(dir, &["init", "-q", "--initial-branch=main"]);
    }

    /// Writes `path` (its content names the message, so each commit changes it), commits with
    /// `message`, and returns the commit.
    fn commit(dir: &Path, path: &str, message: &str) -> String {
        if let Some(parent) = Path::new(path).parent() {
            std::fs::create_dir_all(dir.join(parent)).unwrap();
        }
        std::fs::write(dir.join(path), format!("{message}\n")).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "--no-verify", "-m", message]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn repo_at(dir: &Path) -> CodeRepo {
        CodeRepo {
            configured: "app".to_string(),
            root: std::fs::canonicalize(dir).unwrap(),
        }
    }

    fn code_side(dir: &Path, head: &str, first: Option<&str>) -> CodeSide {
        CodeSide {
            repo: repo_at(dir),
            head: Some(head.to_string()),
            first: first.map(str::to_string),
        }
    }

    // ---- real projects ----

    fn writer() -> Session {
        Session::human("human:qa".into(), Role::Writer).unwrap()
    }

    fn approver() -> Session {
        Session::human("human:qa".into(), Role::Approver).unwrap()
    }

    fn put(r: &mut Rdy, view: &str, ops: Value) -> WriteResult {
        r.write(
            &writer(),
            WriteRequest {
                view: view.into(),
                ops: parse_ops(ops.as_array().unwrap().clone()).unwrap(),
                justification: None,
                message: String::new(),
            },
        )
        .unwrap_or_else(|e| panic!("write to {view}: {e}"))
    }

    fn land(r: &mut Rdy, view: &str) {
        let p = r
            .propose(&writer(), view, view, Some("test summary"))
            .unwrap();
        r.land(&approver(), &p.id).unwrap();
    }

    fn change(w: &WriteResult) -> Hash {
        w.change.parse().unwrap()
    }

    /// Canon: doc `spec`, section `Rules` and claims a ("A holds 30 days."), c ("C stands.")
    /// and b, which references both (pinned to each as created). Returns (a, b, c, section).
    fn landed_spec(r: &mut Rdy) -> (BlockId, BlockId, BlockId, BlockId) {
        let w = put(
            r,
            "seed",
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
                {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
                {"op": "create", "type": "claim", "id": "$a", "parent": "$s", "body": "A holds 30 days."},
                {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "C stands."},
                {"op": "create", "type": "claim", "id": "$b", "parent": "$s", "body": "B builds on {{$a}} and {{$c}}."}
            ]),
        );
        land(r, "seed");
        let get = |k: &str| id(&w.created[k]);
        (get("$a"), get("$b"), get("$c"), get("$s"))
    }

    fn update(r: &mut Rdy, view: &str, target: &BlockId, body: &str) -> Hash {
        change(&put(
            r,
            view,
            json!([{"op": "update", "id": target.to_string(), "body": body}]),
        ))
    }

    // ---- tests ----

    /// tb-2ZED7: each kind's computed close, checked before any answer, and the acts that may
    /// answer it.
    #[test]
    fn cp6_each_kind_has_its_exact_close_and_allowed_acts() {
        assert_eq!(allowed_acts(PlanKind::Update), [PlanAct::Defer]);
        assert_eq!(allowed_acts(PlanKind::Rejustify), [PlanAct::Defer]);
        assert_eq!(allowed_acts(PlanKind::Reaffirm), [PlanAct::Defer]);
        assert_eq!(
            allowed_acts(PlanKind::Confirm),
            [PlanAct::Confirm, PlanAct::Defer]
        );
        assert_eq!(
            allowed_acts(PlanKind::UpdateImplementation),
            [PlanAct::Done, PlanAct::Defer]
        );
        assert_eq!(
            allowed_acts(PlanKind::Tension),
            [PlanAct::Confirm, PlanAct::Dismiss]
        );
        let (_d, r) = project();
        let st = r.read();

        // update: the subject states a removed literal; a content change or a delete closes it
        let a = claim(A, "Wait 30 days.");
        let a2 = claim(A, "Wait 60 days.");
        let p = pin(claim(P, "Wait 30 days per {{c-AAAAA}}."), &a);
        let base = [a.clone(), p.clone()];
        let open = plan(&st, &base, &[a2.clone(), p.clone()]);
        assert_eq!(close_of(&open, A, P, PlanKind::Update), None);
        let item = find(&open, A, P, PlanKind::Update);
        assert_eq!(item.edge, "references");
        assert_eq!(item.id, item_hash(&id(A), P, PlanKind::Update));
        assert_eq!(item.subject_hash, Some(p.content_hash()));
        assert_eq!(item.cause_hash, a2.content_hash());
        let p2 = pin(claim(P, "Wait 60 days per {{c-AAAAA}}."), &a2);
        let done = plan(&st, &base, &[a2.clone(), p2]);
        assert_eq!(
            close_of(&done, A, P, PlanKind::Update),
            Some(PlanOutcome::Updated)
        );
        let gone = plan(&st, &base, std::slice::from_ref(&a2));
        assert_eq!(
            close_of(&gone, A, P, PlanKind::Update),
            Some(PlanOutcome::Updated)
        );
        assert_eq!(
            find(&gone, A, P, PlanKind::Update).subject_hash,
            Some(deleted_identity(&id(P)))
        );

        // rejustify: a confirm on a fully superseded cause; removing every link and reference
        // to it, or deleting the subject, closes it
        let d1 = decision(D1, "Keep 30 days", "accepted");
        let d2 = link(
            decision(D2, "Keep 60 days", "proposed"),
            "supersedes",
            D1,
            None,
        );
        let rq = pin(
            link(claim(R, "Teams follow it."), "decided_by", D1, None),
            &d1,
        );
        let base = [d1.clone(), rq.clone()];
        let open = plan(&st, &base, &[d1.clone(), d2.clone(), rq.clone()]);
        assert_eq!(close_of(&open, D1, R, PlanKind::Rejustify), None);
        assert_eq!(find(&open, D1, R, PlanKind::Rejustify).edge, "decided_by");
        let relinked = link(unlink(rq.clone(), "decided_by"), "decided_by", D2, None);
        let done = plan(&st, &base, &[d1.clone(), d2.clone(), relinked]);
        assert_eq!(
            close_of(&done, D1, R, PlanKind::Rejustify),
            Some(PlanOutcome::Relinked)
        );
        // a deleted subject closes first, as updated (task-6 R1; D-4JMPH, O4)
        let gone = plan(&st, &base, &[d1.clone(), d2.clone()]);
        assert_eq!(
            close_of(&gone, D1, R, PlanKind::Rejustify),
            Some(PlanOutcome::Updated)
        );
        // still citing it in the text keeps it open
        let cited = link(
            unlink(claim(R, "Teams follow {{D-11111}}."), "decided_by"),
            "decided_by",
            D2,
            None,
        );
        let still = plan(&st, &base, &[d1.clone(), d2.clone(), cited]);
        assert_eq!(close_of(&still, D1, R, PlanKind::Rejustify), None);

        // reaffirm: a live decision depending on a changed block; its metadata and pin clear
        // it, a retirement of the subject retires it, and the retirement wins
        let a = claim(A, "A holds.");
        let a2 = claim(A, "A holds firmly.");
        let s = pin(
            link(decision(S, "Build on A", "accepted"), "depends_on", A, None),
            &a,
        );
        let base = [a.clone(), s.clone()];
        let open = plan(&st, &base, &[a2.clone(), s.clone()]);
        assert_eq!(close_of(&open, A, S, PlanKind::Reaffirm), None);
        let s_ok = reaffirmed(pin(s.clone(), &a2), A, Against::Retiring(vec![]));
        let done = plan(&st, &base, &[a2.clone(), s_ok.clone()]);
        assert_eq!(
            close_of(&done, A, S, PlanKind::Reaffirm),
            Some(PlanOutcome::Reaffirmed)
        );
        let s2 = link(
            decision(S2, "Build on A, firmly", "proposed"),
            "supersedes",
            S,
            None,
        );
        let retired = plan(&st, &base, &[a2.clone(), s.clone(), s2.clone()]);
        assert_eq!(
            close_of(&retired, A, S, PlanKind::Reaffirm),
            Some(PlanOutcome::Retired)
        );
        let both = plan(&st, &base, &[a2.clone(), s_ok, s2]);
        assert_eq!(
            close_of(&both, A, S, PlanKind::Reaffirm),
            Some(PlanOutcome::Retired),
            "retirement wins over re-affirmation"
        );

        // confirm: its suspect cleared by a repin closes it; a rewrite does not
        let b = pin(claim(B, "B builds on {{c-AAAAA}}."), &a);
        let base = [a.clone(), b.clone()];
        let open = plan(&st, &base, &[a2.clone(), b.clone()]);
        assert_eq!(close_of(&open, A, B, PlanKind::Confirm), None);
        let done = plan(&st, &base, &[a2.clone(), pin(b.clone(), &a2)]);
        assert_eq!(
            close_of(&done, A, B, PlanKind::Confirm),
            Some(PlanOutcome::Repinned)
        );
        let rewritten = pin(claim(B, "B builds on {{c-AAAAA}}, firmly."), &a2);
        let still = plan(&st, &base, &[a2.clone(), rewritten]);
        assert_eq!(
            close_of(&still, A, B, PlanKind::Confirm),
            None,
            "a content rewrite is no repin"
        );

        // update_implementation: a later commit that touched the file and cites the cause
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);
        let first = commit(dir, "f.rs", "start\n\nImplements: c-AAAAA");
        let sides = sides(&st, std::slice::from_ref(&a), std::slice::from_ref(&a2));
        let open = compute_in(
            &st,
            &sides,
            Some(&[code_side(dir, &first, Some(&first))]),
            MAX_PLAN_ITEMS,
        )
        .unwrap();
        assert_eq!(
            close_of(&open, A, "app:f.rs", PlanKind::UpdateImplementation),
            None
        );
        let later = commit(dir, "f.rs", "follow A\n\nImplements: c-AAAAA");
        let done = compute_in(
            &st,
            &sides,
            Some(&[code_side(dir, &later, Some(&first))]),
            MAX_PLAN_ITEMS,
        )
        .unwrap();
        assert_eq!(
            close_of(&done, A, "app:f.rs", PlanKind::UpdateImplementation),
            Some(PlanOutcome::Committed)
        );
        let code = find(&done, A, "app:f.rs", PlanKind::UpdateImplementation);
        assert_eq!(code.edge, "implements");
        assert_eq!(code.subject_hash, None);
        assert_eq!(code.cause_hash, a2.content_hash());
    }

    /// O3: work the version already did stays in the plan, closed: an updated, a deleted, a
    /// relinked, a repinned, a re-affirmed and a retired subject.
    #[test]
    fn cp6_closed_work_stays_in_the_plan() {
        let (_d, r) = project();
        let st = r.read();
        let a = claim(A, "Wait 30 days.");
        let a2 = claim(A, "Wait 60 days.");
        let d1 = decision(D1, "Keep 10 hours", "accepted");
        let base = vec![
            a.clone(),
            pin(claim(P, "Wait 30 days per {{c-AAAAA}}."), &a),
            pin(claim(Q, "Also 30 days per {{c-AAAAA}}."), &a),
            pin(claim(B, "B builds on {{c-AAAAA}}."), &a),
            d1.clone(),
            pin(
                link(claim(R, "Teams follow it."), "decided_by", D1, None),
                &d1,
            ),
            pin(
                link(decision(S, "Build on A", "accepted"), "depends_on", A, None),
                &a,
            ),
            pin(
                link(decision(T, "Hold A", "accepted"), "depends_on", A, None),
                &a,
            ),
        ];
        let fin = vec![
            a2.clone(),
            pin(claim(P, "Wait 60 days per {{c-AAAAA}}."), &a2),
            pin(claim(B, "B builds on {{c-AAAAA}}."), &a2),
            d1.clone(),
            link(
                decision(D2, "Keep 12 hours", "proposed"),
                "supersedes",
                D1,
                None,
            ),
            link(claim(R, "Teams follow it."), "decided_by", D2, None),
            reaffirmed(
                pin(
                    link(decision(S, "Build on A", "accepted"), "depends_on", A, None),
                    &a2,
                ),
                A,
                Against::Retiring(vec![]),
            ),
            pin(
                link(decision(T, "Hold A", "accepted"), "depends_on", A, None),
                &a,
            ),
            link(
                decision(T2, "Hold A, firmly", "proposed"),
                "supersedes",
                T,
                None,
            ),
        ];
        let p = plan(&st, &base, &fin);
        let mut want = vec![
            (
                A.to_string(),
                P.to_string(),
                PlanKind::Update,
                Some(PlanOutcome::Updated),
            ),
            (
                A.to_string(),
                Q.to_string(),
                PlanKind::Update,
                Some(PlanOutcome::Updated),
            ),
            (
                A.to_string(),
                B.to_string(),
                PlanKind::Confirm,
                Some(PlanOutcome::Repinned),
            ),
            (
                D1.to_string(),
                R.to_string(),
                PlanKind::Rejustify,
                Some(PlanOutcome::Relinked),
            ),
            (
                A.to_string(),
                S.to_string(),
                PlanKind::Reaffirm,
                Some(PlanOutcome::Reaffirmed),
            ),
            (
                A.to_string(),
                T.to_string(),
                PlanKind::Reaffirm,
                Some(PlanOutcome::Retired),
            ),
            // nb8 (D-YXBXH, TASK-978 X2): B, unchanged, is the section neighbor of P, whose text
            // changed, and of Q, which the version deletes
            (P.to_string(), B.to_string(), PlanKind::Confirm, None),
            (Q.to_string(), B.to_string(), PlanKind::Confirm, None),
        ];
        // in item order: by full item hash
        want.sort_by_key(|(c, s, k, _)| item_hash(&id(c), s, *k));
        assert_eq!(doc_items(&p), want);
        let ids: Vec<Hash> = p.items.iter().map(|i| i.id).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted);
    }

    /// p-9ZENG: one subject with two causes has two items, and each id is the same in a later
    /// version of the proposal.
    #[test]
    fn cp6_two_causes_keep_two_stable_item_ids() {
        let (_d, mut r) = project();
        let (a, b, c, _s) = landed_spec(&mut r);
        update(&mut r, "w", &a, "A holds now.");
        update(&mut r, "w", &c, "C stands now.");
        let v1 = r.propose(&writer(), "w", "w", None).unwrap();
        let of = |r: &Rdy, v: &str| {
            let st = r.read();
            let p = st.reader().proposal(&v.parse().unwrap()).unwrap();
            compute(&st, "w", &p.changes, p.canon_at, None, &[], &[]).unwrap()
        };
        let first = of(&r, &v1.id);
        let want = vec![
            (a.to_string(), b.to_string(), PlanKind::Confirm, None),
            (c.to_string(), b.to_string(), PlanKind::Confirm, None),
        ];
        let mut want_sorted = want.clone();
        want_sorted.sort_by_key(|(x, s, k, _)| item_hash(&id(x), s, *k));
        assert_eq!(doc_items(&first), want_sorted);
        assert_eq!(
            find(&first, a.as_str(), b.as_str(), PlanKind::Confirm).id,
            item_hash(&a, b.as_str(), PlanKind::Confirm)
        );
        assert!(first.code_unavailable);
        // a later version with one more change keeps both ids
        put(
            &mut r,
            "w",
            json!([{"op": "create", "type": "doc", "id": "$x", "fields": {"name": "more", "title": "More", "doc_type": "page"}}]),
        );
        let v2 = r.propose(&writer(), "w", "w", None).unwrap();
        assert_ne!(v1.id, v2.id);
        let second = of(&r, &v2.id);
        let ids = |p: &ComputedPlan| p.items.iter().map(|i| i.id).collect::<Vec<_>>();
        assert_eq!(ids(&first), ids(&second));
    }

    /// D-NJ2SP: only the net state counts: an edit undone before the proposal and a block
    /// created and then deleted leave no item.
    #[test]
    fn cp6_net_undo_and_create_delete_leave_no_debt() {
        let (_d, mut r) = project();
        let (a, _b, _c, s) = landed_spec(&mut r);
        let mut changes = vec![update(&mut r, "u", &a, "A holds 60 days.")];
        changes.push(update(&mut r, "u", &a, "A holds 30 days."));
        let made = put(
            &mut r,
            "u",
            json!([{"op": "create", "type": "claim", "id": "$x", "parent": s.to_string(), "body": format!("X cites {{{{{a}}}}}.")}]),
        );
        changes.push(change(&made));
        changes.push(change(&put(
            &mut r,
            "u",
            json!([{"op": "delete", "id": made.created["$x"]}]),
        )));
        let st = r.read();
        assert_eq!(*st.included("u"), changes);
        let p = compute(&st, "u", &changes, st.canon_head(), None, &[], &[]).unwrap();
        assert_eq!(rows(&p), vec![]);
        assert_eq!(p.code_files, 0);
        // the first edit alone owes the confirm, and nb8's neighbor confirm of c
        let p = compute(&st, "u", &changes[..1], st.canon_head(), None, &[], &[]).unwrap();
        assert_eq!(doc_items(&p).len(), 2, "{:#?}", rows(&p));
    }

    /// A version recorded on an earlier canon is read on that canon (its `canon_at`), not on
    /// the canon that landed since.
    #[test]
    fn cp6_an_earlier_canon_baseline_is_read_as_recorded() {
        let (_d, mut r) = project();
        let (a, b, c, _s) = landed_spec(&mut r);
        update(&mut r, "w", &a, "A holds now.");
        let v = r.propose(&writer(), "w", "w", None).unwrap();
        let of = |r: &Rdy| {
            let st = r.read();
            let p = st.reader().proposal(&v.id.parse().unwrap()).unwrap();
            (
                p.canon_at,
                compute(&st, "w", &p.changes, p.canon_at, None, &[], &[]).unwrap(),
            )
        };
        let (at, before) = of(&r);
        // b's confirm, and nb8's neighbor confirm of c, in item order
        let mut want = vec![
            (a.to_string(), b.to_string(), PlanKind::Confirm, None),
            (a.to_string(), c.to_string(), PlanKind::Confirm, None),
        ];
        want.sort_by_key(|(x, s, k, _)| item_hash(&id(x), s, *k));
        assert_eq!(rows(&before), want);
        // canon moves on: another view lands its own edit of a
        put(
            &mut r,
            "x",
            json!([{"op": "update", "id": a.to_string(), "body": "A holds, landed."}]),
        );
        land(&mut r, "x");
        assert_ne!(r.read().canon_head(), at);
        let (_, after) = of(&r);
        // on today's canon the version no longer applies; on its own it reads as it did
        let st = r.read();
        let p = st.reader().proposal(&v.id.parse().unwrap()).unwrap();
        assert!(compute(&st, "w", &p.changes, st.canon_head(), None, &[], &[]).is_err());
        assert_eq!(after, before);
    }

    /// A subset proposal reads only its selected changes: a repin in a change it leaves out does
    /// not close its item.
    #[test]
    fn cp6_subset_uses_only_its_selected_changes() {
        let (_d, mut r) = project();
        let (a, b, _c, _s) = landed_spec(&mut r);
        let edit = update(&mut r, "w", &a, "A holds now.");
        let repin = change(&put(
            &mut r,
            "w",
            json!([{"op": "repin", "id": b.to_string(), "targets": [a.to_string()]}]),
        ));
        let st = r.read();
        let all = compute(&st, "w", &[edit, repin], st.canon_head(), None, &[], &[]).unwrap();
        assert_eq!(
            close_of(&all, a.as_str(), b.as_str(), PlanKind::Confirm),
            Some(PlanOutcome::Repinned)
        );
        let subset = compute(&st, "w", &[edit], st.canon_head(), None, &[], &[]).unwrap();
        assert_eq!(
            close_of(&subset, a.as_str(), b.as_str(), PlanKind::Confirm),
            None
        );
        assert_eq!(
            find(&subset, a.as_str(), b.as_str(), PlanKind::Confirm).id,
            find(&all, a.as_str(), b.as_str(), PlanKind::Confirm).id
        );
    }

    /// p-0HXT0: a confirm from a reach (a refine) or a neighbour (a link that cannot make the
    /// subject suspect) has no suspect to clear: a pin never closes it.
    #[test]
    fn cp6_reach_without_suspect_requires_a_reasoned_confirm() {
        let (_d, r) = project();
        let st = r.read();
        let d1 = decision(D1, "Keep A", "accepted");
        let a = claim(A, "A holds.");
        let a2 = claim(A, "A holds now.");
        let g = pin(
            link(claim(G, "G follows the rule."), "decided_by", D1, None),
            &d1,
        );
        let n = pin(link(claim(N, "N notes it."), "describes", A, None), &a);
        let d3 = link(
            decision(D3, "Keep A, in short", "proposed"),
            "refines",
            D1,
            None,
        );
        let base = [d1.clone(), a.clone(), g.clone(), n.clone()];
        let p = plan(
            &st,
            &base,
            &[d1.clone(), a2.clone(), g.clone(), n.clone(), d3.clone()],
        );
        assert_eq!(close_of(&p, D1, G, PlanKind::Confirm), None);
        assert_eq!(find(&p, D1, G, PlanKind::Confirm).edge, "refines");
        assert_eq!(close_of(&p, A, N, PlanKind::Confirm), None);
        assert_eq!(find(&p, A, N, PlanKind::Confirm).edge, "describes");
        assert!(
            p.items.iter().all(|i| i.subject != D3 && i.subject != D1),
            "{:#?}",
            rows(&p)
        );
        // pins written again change nothing: both still need a confirm with a reason
        let p = plan(
            &st,
            &base,
            &[
                d1.clone(),
                a2.clone(),
                pin(g.clone(), &d1),
                pin(n.clone(), &a2),
                d3,
            ],
        );
        assert_eq!(close_of(&p, D1, G, PlanKind::Confirm), None);
        assert_eq!(close_of(&p, A, N, PlanKind::Confirm), None);
    }

    /// D-ERKCP: a changed or deleted block of any type is a cause of code items, and so is a
    /// decision the version supersedes (in whole or in part) or revokes.
    #[test]
    fn cp6_all_block_types_can_cause_code_items() {
        let (_d, r) = project();
        let st = r.read();
        const PR: &str = "p-PPPPP";
        const SX: &str = "s-XXXXX";
        const D9: &str = "D-99999";
        const D10: &str = "D-10000";
        const RV: &str = "D-RRRRR";
        const RK: &str = "D-RRRR2";
        let sx = text(block(SX, "section", Some(DOC), ""), "title", "Other");
        let base = vec![
            claim(A, "A holds."),
            block(PR, "prose", Some(SEC), "Some prose."),
            sx.clone(),
            decision(D1, "Keep it", "accepted"),
            claim(Q, "Q goes."),
            decision(D9, "Keep both", "accepted"),
            decision(RV, "Keep this", "accepted"),
        ];
        let fin = vec![
            claim(A, "A holds now."),
            block(PR, "prose", Some(SEC), "Other prose."),
            text(sx, "title", "Renamed"),
            decision(D1, "Keep it", "accepted"),
            link(
                decision(D2, "Keep the other", "proposed"),
                "supersedes",
                D1,
                None,
            ),
            decision(D9, "Keep both", "accepted"),
            link(
                decision(D10, "Keep one", "proposed"),
                "supersedes",
                D9,
                Some("the second"),
            ),
            decision(RV, "Keep this", "accepted"),
            link(decision(RK, "Drop this", "proposed"), "revokes", RV, None),
        ];
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);
        for (file, cause) in [
            ("a.rs", A),
            ("p.rs", PR),
            ("s.rs", SX),
            ("d1.rs", D1),
            ("q.rs", Q),
            ("d9.rs", D9),
            ("rv.rs", RV),
        ] {
            commit(dir, file, &format!("{file}\n\nImplements: {cause}"));
        }
        let head = git(dir, &["rev-parse", "HEAD"]);
        let p = compute_in(
            &st,
            &sides(&st, &base, &fin),
            Some(&[code_side(dir, &head, Some(&head))]),
            MAX_PLAN_ITEMS,
        )
        .unwrap();
        let code: Vec<(String, String)> = p
            .items
            .iter()
            .filter(|i| i.kind == PlanKind::UpdateImplementation)
            .map(|i| (i.cause.to_string(), i.subject.clone()))
            .collect();
        let mut want: Vec<(String, String)> = [
            (A, "a.rs"),
            (PR, "p.rs"),
            (SX, "s.rs"),
            (D1, "d1.rs"),
            (Q, "q.rs"),
            (D9, "d9.rs"),
            (RV, "rv.rs"),
        ]
        .iter()
        .map(|(c, f)| (c.to_string(), format!("app:{f}")))
        .collect();
        want.sort_by_key(|(c, s)| item_hash(&id(c), s, PlanKind::UpdateImplementation));
        assert_eq!(code, want);
        assert_eq!(p.code_files, 7);
        assert!(!p.code_unavailable);
        assert_eq!(
            find(&p, Q, "app:q.rs", PlanKind::UpdateImplementation).cause_hash,
            deleted_identity(&id(Q))
        );
        assert_eq!(
            deleted_identity(&id(Q)),
            Hash::of(&[b"rdy-plan-deleted\0".as_slice(), Q.as_bytes()].concat())
        );
        assert!(p.items.iter().all(|i| i.close.is_none()));
        // no linked repo: no code item, and the plan says so
        let none = plan(&st, &base, &fin);
        assert!(none.code_unavailable);
        assert_eq!(none.code_files, 0);
        assert!(
            none.items
                .iter()
                .all(|i| i.kind != PlanKind::UpdateImplementation)
        );
    }

    /// p-E9MA3: a tracking edit, a move, a repin, a re-affirmation and a refine change no
    /// content, and a new block has no baseline: none causes a code item; nor does a `reflects`
    /// glob.
    #[test]
    fn cp6_tracking_move_repin_reaffirm_and_refine_do_not_cause_code_items() {
        let (_d, r) = project();
        let st = r.read();
        const M: &str = "c-MMMMM";
        const SX: &str = "s-XXXXX";
        const RF: &str = "c-FFFFF";
        const NEW: &str = "c-WWWWW";
        const K: &str = "c-KKKKK";
        let tracking = Tracking::new(BTreeMap::from([(
            "claim".to_string(),
            BTreeSet::from(["owner".to_string()]),
        )]));
        let a = text(claim(A, "A holds."), "owner", "ann");
        let d1 = decision(D1, "Keep A", "accepted");
        let s = link(decision(S, "Build on A", "accepted"), "depends_on", A, None);
        let mut b = claim(B, "B builds on {{c-AAAAA}}.");
        b.pins.insert(id(A), Hash::of(b"an old version"));
        let reflects = FieldValue::List(vec![FieldValue::Str("src/*.rs".into())]);
        let rf = field(
            claim(RF, "R reflects the code."),
            "reflects",
            reflects.clone(),
        );
        let sx = text(block(SX, "section", Some(DOC), ""), "title", "Other");
        let base = vec![
            a.clone(),
            claim(M, "M moves."),
            sx.clone(),
            b.clone(),
            s.clone(),
            d1.clone(),
            rf,
            claim(K, "K changes."),
        ];
        let mut moved = claim(M, "M moves.");
        moved.parent = Some(id(SX));
        moved.order = "b0".into();
        let fin = vec![
            text(claim(A, "A holds."), "owner", "bob"),
            moved,
            sx,
            pin(b.clone(), &claim(A, "A holds.")),
            reaffirmed(pin(s, &a), A, Against::Retiring(vec![])),
            d1,
            link(
                decision(D3, "Keep A, in short", "proposed"),
                "refines",
                D1,
                None,
            ),
            field(claim(RF, "R reflects the code, now."), "reflects", reflects),
            claim(NEW, "W is new."),
            claim(K, "K changed."),
        ];
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);
        for (file, cause) in [
            ("a.rs", A),
            ("m.rs", M),
            ("b.rs", B),
            ("s.rs", S),
            ("d1.rs", D1),
            ("w.rs", NEW),
            ("k.rs", K),
        ] {
            commit(dir, file, &format!("{file}\n\nImplements: {cause}"));
        }
        let head = commit(dir, "src/x.rs", "reflected, no trailer");
        let sides = sides_with(&st, tracking, &base, &fin);
        assert!(sides.written.contains(&id(A)) && sides.written.contains(&id(M)));
        let p = compute_in(
            &st,
            &sides,
            Some(&[code_side(dir, &head, Some(&head))]),
            MAX_PLAN_ITEMS,
        )
        .unwrap();
        let code: Vec<_> = rows(&p)
            .into_iter()
            .filter(|r| r.2 == PlanKind::UpdateImplementation)
            .collect();
        // only the content change is a cause (the control)
        assert_eq!(
            code,
            vec![(
                K.to_string(),
                "app:k.rs".to_string(),
                PlanKind::UpdateImplementation,
                None
            )]
        );
        assert_eq!(p.code_files, 1);
        assert!(!p.code_unavailable);
    }

    /// D-ERKCP, O5: a code item closes when a commit after the chain's first HEAD, reached from
    /// the version's HEAD, touched the file and cites the cause or a decision of the version.
    #[test]
    fn cp6_code_close_uses_first_heads_and_matching_touch() {
        let (d, mut r) = project();
        let (a, _b, _c, section) = landed_spec(&mut r);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);
        let h1 = commit(dir, "f.rs", &format!("start\n\nImplements: {a}"));
        let cfg = d.path().join(".rdy.yaml");
        let mut text = std::fs::read_to_string(&cfg).unwrap();
        text.push_str("code_repos: [app]\n");
        std::fs::write(&cfg, text).unwrap();
        std::fs::create_dir_all(d.path().join(".rdy")).unwrap();
        std::fs::write(
            d.path().join(".rdy/local.yaml"),
            format!(
                "code_paths:\n  app: {}\n",
                serde_json::to_string(&dir.display().to_string()).unwrap()
            ),
        )
        .unwrap();
        let edit = update(&mut r, "w", &a, "A holds now.");
        let made = r
            .decide(
                &writer(),
                "w",
                crate::DecisionInput {
                    parent: section.to_string(),
                    statement: "Hold A".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let dn = made.created["$decision"].clone();
        let changes = r.read().included("w").to_vec();
        assert!(changes.contains(&edit));
        let head = |h: &str| {
            vec![PlanHead {
                repo: "app".into(),
                head: Some(h.to_string()),
            }]
        };
        let at = |r: &Rdy, now: &str, first: &[PlanHead]| {
            let st = r.read();
            compute(&st, "w", &changes, st.canon_head(), None, &head(now), first).unwrap()
        };
        let f =
            |p: &ComputedPlan| close_of(p, a.as_str(), "app:f.rs", PlanKind::UpdateImplementation);
        // a later touch that cites another block closes nothing
        let h2 = commit(dir, "f.rs", "touch\n\nImplements: c-ZZZZZ");
        assert_eq!(f(&at(&r, &h2, &head(&h1))), None);
        // a later commit that cites the version's decision but misses the file closes nothing
        commit(dir, "g.rs", &format!("other\n\nImplements: {dn}"));
        let p = at(&r, &git(dir, &["rev-parse", "HEAD"]), &head(&h1));
        assert_eq!(f(&p), None);
        assert_eq!(p.code_files, 1, "{:#?}", rows(&p));
        // a later touch citing a decision of the version closes it
        let h4 = commit(dir, "f.rs", &format!("follow\n\nImplements: {dn}"));
        assert_eq!(f(&at(&r, &h4, &head(&h1))), Some(PlanOutcome::Committed));
        // from a first HEAD at the version's HEAD nothing is later
        assert_eq!(f(&at(&r, &h4, &head(&h4))), None);
        // no chain: the captured HEAD is both ends
        assert_eq!(f(&at(&r, &h4, &[])), None);
        // the cause itself closes it too
        let h5 = commit(dir, "f.rs", &format!("again\n\nImplements: {a}"));
        assert_eq!(f(&at(&r, &h5, &head(&h4))), Some(PlanOutcome::Committed));
        // no linked repo captured: code unavailable, no code item
        let st = r.read();
        let p = compute(&st, "w", &changes, st.canon_head(), None, &[], &[]).unwrap();
        assert!(p.code_unavailable);
        assert!(
            p.items
                .iter()
                .all(|i| i.kind != PlanKind::UpdateImplementation)
        );
    }

    /// The plan is refused whole past its item bound; nothing is cut to fit.
    #[test]
    fn cp6_limit_is_refused_before_a_partial_plan() {
        assert_eq!(MAX_PLAN_ITEMS, 100_000);
        let e = limit_error(MAX_PLAN_ITEMS);
        assert_eq!(e.code, E_LIMIT);
        assert_eq!(e.message, "change plan exceeds 100000 plan items");
        assert_eq!(e.fix, "split the change into smaller proposals");
        let (_d, r) = project();
        let st = r.read();
        let a = claim(A, "A holds.");
        let base = [
            a.clone(),
            pin(claim(B, "B builds on {{c-AAAAA}}."), &a),
            pin(claim(C, "C builds on {{c-AAAAA}}."), &a),
        ];
        let fin = [claim(A, "A holds now."), base[1].clone(), base[2].clone()];
        let sides = sides(&st, &base, &fin);
        assert_eq!(compute_in(&st, &sides, None, 2).unwrap().items.len(), 2);
        let e = compute_in(&st, &sides, None, 1).unwrap_err();
        assert_eq!(e.code, E_LIMIT);
        assert_eq!(e.message, "change plan exceeds 1 plan items");
        assert_eq!(e.fix, "split the change into smaller proposals");
    }

    /// The re-affirm fix names the act that answers it (FW-R6 shipped).
    #[test]
    fn cp6_reaffirm_fix_is_actionable() {
        assert_eq!(
            REAFFIRM_FIX,
            "if it still holds, re-affirm it with a reaffirm op; otherwise supersede it"
        );
    }

    /// An existing refiner that also depends on its target keeps that dependency: only the
    /// version's own lineage links are the change. Accepted S refines and depends on D1; the
    /// version supersedes D1 with D2, so S owes an answer on D1. D2 is only proposed, so S is not
    /// suspect on D1 and the item is a confirm, not a reaffirm the reaffirm op would refuse
    /// (D-ATBP6).
    #[test]
    fn cp6_an_existing_refiner_keeps_its_own_dependency() {
        let (_d, r) = project();
        let st = r.read();
        let d1 = decision(D1, "Keep 30 days", "accepted");
        let s = pin(
            link(
                link(
                    decision(S, "Keep 30 days for teams", "accepted"),
                    "refines",
                    D1,
                    None,
                ),
                "depends_on",
                D1,
                None,
            ),
            &d1,
        );
        let d2 = link(
            decision(D2, "Keep 60 days", "proposed"),
            "supersedes",
            D1,
            None,
        );
        let p = plan(&st, &[d1.clone(), s.clone()], &[d1, s, d2]);
        assert_eq!(
            doc_items(&p),
            vec![(D1.to_string(), S.to_string(), PlanKind::Confirm, None)]
        );
        assert_eq!(find(&p, D1, S, PlanKind::Confirm).edge, "depends_on");
    }

    /// p-0HXT0: a reach on a link the version itself writes still needs a reasoned confirm.
    /// G is ungoverned; the version links it to D1 and refines D1 with D3.
    #[test]
    fn cp6_a_reach_on_new_governance_still_needs_a_confirm() {
        let (_d, r) = project();
        let st = r.read();
        let d1 = decision(D1, "Keep A", "accepted");
        let g = claim(G, "G follows the rule.");
        let governed = pin(link(g.clone(), "decided_by", D1, None), &d1);
        let d3 = link(
            decision(D3, "Keep A, in short", "proposed"),
            "refines",
            D1,
            None,
        );
        let p = plan(&st, &[d1.clone(), g], &[d1, governed, d3]);
        assert_eq!(
            doc_items(&p),
            vec![(D1.to_string(), G.to_string(), PlanKind::Confirm, None)]
        );
        assert_eq!(find(&p, D1, G, PlanKind::Confirm).edge, "refines");
    }

    /// Final review F5: every outcome an answer gives an item of a kind and edge is one the
    /// store's shared matrix lets that kind and edge seal in the encoding a new seal takes
    /// (PLAN encoding 2). A neighbor update's confirm is that encoding's only addition.
    #[test]
    fn cp6_fix1_answer_outcomes_are_in_the_stores_matrix() {
        use rdy_model::encoding::PLAN_NEIGHBOR_ENCODING;
        use rdy_model::plan::{outcome_allowed, outcome_allowed_in};
        for kind in [
            PlanKind::Update,
            PlanKind::Rejustify,
            PlanKind::Reaffirm,
            PlanKind::Confirm,
            PlanKind::UpdateImplementation,
        ] {
            for edge in [NEIGHBOR_EDGE, "references", "depends_on"] {
                for act in allowed_acts_on(kind, edge) {
                    let outcome = match act {
                        PlanAct::Confirm => PlanOutcome::Confirmed,
                        PlanAct::Done => PlanOutcome::Done,
                        PlanAct::Defer => PlanOutcome::Deferred,
                        PlanAct::Dismiss => PlanOutcome::Dismissed,
                    };
                    assert!(
                        outcome_allowed_in(PLAN_NEIGHBOR_ENCODING, kind, edge, outcome),
                        "{kind:?}/{edge}/{outcome:?}"
                    );
                    let added = kind == PlanKind::Update && edge == NEIGHBOR_EDGE;
                    assert_eq!(
                        outcome_allowed(kind, outcome),
                        !added || *act != PlanAct::Confirm
                    );
                }
            }
            for act in allowed_acts(kind) {
                let outcome = match act {
                    PlanAct::Confirm => PlanOutcome::Confirmed,
                    PlanAct::Done => PlanOutcome::Done,
                    PlanAct::Defer => PlanOutcome::Deferred,
                    PlanAct::Dismiss => PlanOutcome::Dismissed,
                };
                assert!(outcome_allowed(kind, outcome), "{kind:?}/{outcome:?}");
            }
            assert!(outcome_allowed(kind, PlanOutcome::Open), "{kind:?}");
        }
        assert_eq!(
            allowed_acts_on(PlanKind::Update, NEIGHBOR_EDGE),
            [PlanAct::Confirm, PlanAct::Defer]
        );
        assert_eq!(
            allowed_acts_on(PlanKind::Update, "references"),
            [PlanAct::Defer]
        );
    }

    /// A repeated re-affirmation (the same reason and `against`, only the pin moves) is a
    /// re-affirmation for code closes too, as it is for the document item.
    #[test]
    fn cp6_a_repeated_reaffirmation_closes_its_code_item() {
        let (_d, r) = project();
        let st = r.read();
        let a = claim(A, "A holds.");
        let a2 = claim(A, "A holds firmly.");
        let s = link(decision(S, "Build on A", "accepted"), "depends_on", A, None);
        let before = reaffirmed(pin(s.clone(), &a), A, Against::Retiring(vec![]));
        let after = reaffirmed(pin(s, &a2), A, Against::Retiring(vec![]));
        assert_eq!(
            before.fields.get(engine_fields::REAFFIRMED),
            after.fields.get(engine_fields::REAFFIRMED)
        );
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);
        let first = commit(dir, "f.rs", "start\n\nImplements: c-AAAAA");
        let later = commit(dir, "f.rs", "follow S\n\nImplements: D-SSSSS");
        let sides = sides(&st, &[a, before], &[a2, after]);
        let p = compute_in(
            &st,
            &sides,
            Some(&[code_side(dir, &later, Some(&first))]),
            MAX_PLAN_ITEMS,
        )
        .unwrap();
        assert_eq!(
            close_of(&p, A, S, PlanKind::Reaffirm),
            Some(PlanOutcome::Reaffirmed)
        );
        assert_eq!(
            close_of(&p, A, "app:f.rs", PlanKind::UpdateImplementation),
            Some(PlanOutcome::Committed)
        );
    }

    /// The bound stops the plan at the first candidate past it: no later pair is judged.
    #[test]
    fn cp6_the_limit_stops_at_the_first_excess_candidate() {
        use crate::consequence::PLAN_PAIRS_JUDGED;
        let (_d, r) = project();
        let st = r.read();
        let a = claim(A, "A holds.");
        let deps = [
            pin(claim(B, "B builds on {{c-AAAAA}}."), &a),
            pin(claim(C, "C builds on {{c-AAAAA}}."), &a),
            pin(claim(P, "P builds on {{c-AAAAA}}."), &a),
        ];
        let mut base = vec![a];
        base.extend(deps.iter().cloned());
        let mut fin = vec![claim(A, "A holds now.")];
        fin.extend(deps.iter().cloned());
        let sides = sides(&st, &base, &fin);
        let judged = |limit: usize| {
            PLAN_PAIRS_JUDGED.with(|c| c.set(0));
            let out = compute_in(&st, &sides, None, limit);
            (out, PLAN_PAIRS_JUDGED.with(|c| c.get()))
        };
        let (all, n) = judged(3);
        assert_eq!(all.unwrap().items.len(), 3);
        assert_eq!(n, 3);
        let (refused, n) = judged(1);
        assert_eq!(
            refused.unwrap_err().message,
            "change plan exceeds 1 plan items"
        );
        assert_eq!(n, 2, "the plan stops at the second candidate");
    }

    /// task-6 R1 (D-4JMPH, O4): a deleted subject closes first, as updated, whatever its kind:
    /// a confirm, a reach and a neighbour too. The item stays, with the deleted identity.
    #[test]
    fn cp6_a_deleted_subject_closes_as_updated() {
        // the review's case through the public write path: b references a without its
        // literals; the version changes a and deletes b
        let (_d, mut r) = project();
        let (a, b, c, _s) = landed_spec(&mut r);
        let mut changes = vec![update(&mut r, "w", &a, "A holds now.")];
        changes.push(change(&put(
            &mut r,
            "w",
            json!([{"op": "delete", "id": b.to_string()}]),
        )));
        let st = r.read();
        let p = compute(&st, "w", &changes, st.canon_head(), None, &[], &[]).unwrap();
        // nb8: c, unchanged, confirms as the section neighbor of a (edited) and of b (deleted)
        let mut want = vec![
            (
                a.to_string(),
                b.to_string(),
                PlanKind::Confirm,
                Some(PlanOutcome::Updated),
            ),
            (a.to_string(), c.to_string(), PlanKind::Confirm, None),
            (b.to_string(), c.to_string(), PlanKind::Confirm, None),
        ];
        want.sort_by_key(|(x, s, k, _)| item_hash(&id(x), s, *k));
        assert_eq!(rows(&p), want);
        assert_eq!(
            find(&p, a.as_str(), b.as_str(), PlanKind::Confirm).subject_hash,
            Some(deleted_identity(&b))
        );

        // a reach and a neighbour with a deleted subject
        let (_d, r) = project();
        let st = r.read();
        let d1 = decision(D1, "Keep A", "accepted");
        let a = claim(A, "A holds.");
        let g = pin(
            link(claim(G, "G follows the rule."), "decided_by", D1, None),
            &d1,
        );
        let n = pin(link(claim(N, "N notes it."), "describes", A, None), &a);
        let d3 = link(
            decision(D3, "Keep A, in short", "proposed"),
            "refines",
            D1,
            None,
        );
        let base = [d1.clone(), a, g, n];
        let p = plan(&st, &base, &[d1.clone(), claim(A, "A holds now."), d3]);
        let mut want = vec![
            (
                D1.to_string(),
                G.to_string(),
                PlanKind::Confirm,
                Some(PlanOutcome::Updated),
            ),
            (
                A.to_string(),
                N.to_string(),
                PlanKind::Confirm,
                Some(PlanOutcome::Updated),
            ),
        ];
        want.sort_by_key(|(c, s, k, _)| item_hash(&id(c), s, *k));
        assert_eq!(doc_items(&p), want);
        assert_eq!(find(&p, D1, G, PlanKind::Confirm).edge, "refines");
        assert_eq!(find(&p, A, N, PlanKind::Confirm).edge, "describes");

        // a re-affirm subject deleted closes as updated too, not retired
        let a = claim(A, "A holds.");
        let s = pin(
            link(decision(S, "Build on A", "accepted"), "depends_on", A, None),
            &a,
        );
        let p = plan(&st, &[a, s], &[claim(A, "A holds now.")]);
        assert_eq!(
            close_of(&p, A, S, PlanKind::Reaffirm),
            Some(PlanOutcome::Updated)
        );
    }

    /// ab3 (D-YAY1G): the as-built items count against the one item bound: the first one past
    /// it refuses the whole plan.
    #[test]
    fn ab3_as_built_items_count_against_the_item_cap() {
        let (_d, r) = project();
        let st = r.read();
        let d = |built: &str| text(decision(D1, "Ship it.", "accepted"), "built", built);
        let planned = |i: &str| {
            link(
                field(claim(i, "Planned."), "planned", FieldValue::Bool(true)),
                "decided_by",
                D1,
                None,
            )
        };
        let base = [d("1.0.0"), planned(P), planned(Q)];
        let fin = [d("2.0.0"), planned(P), planned(Q)];
        let t = Tracking::new(BTreeMap::from([(
            DECISION.to_string(),
            BTreeSet::from([BUILT_FIELD.to_string()]),
        )]));
        let sides = sides_with(&st, t, &base, &fin);
        let all = compute_in(&st, &sides, None, 2).unwrap();
        assert_eq!(rows(&all), {
            let mut want = vec![
                (D1.to_string(), P.to_string(), PlanKind::Confirm, None),
                (D1.to_string(), Q.to_string(), PlanKind::Confirm, None),
            ];
            want.sort_by_key(|(c, s, k, _)| item_hash(&id(c), s, *k));
            want
        });
        assert!(all.items.iter().all(|i| i.edge == BUILT_EDGE));
        let e = compute_in(&st, &sides, None, 1).unwrap_err();
        assert_eq!(e.code, E_LIMIT);
        assert_eq!(e.message, "change plan exceeds 1 plan items");
    }
}
