//! Readiness check 1 (D-ME2HD item 1, O3): each change of a version that touches stable content
//! records a briefing that was current when it was written.
//!
//! A change is judged on the state it was written on (ruling task-8 F2), as the write funnel
//! judged it: the canon of the version's `canon_at` chain that the log holds before the change
//! (a doc that canon makes stable after the write does not count), plus the version's earlier
//! changes, in order (a block an earlier change made draft, or moved out of a stable doc, is a
//! draft for the later one). So a change the funnel accepted with no briefing is never refused.
//!
//! A change needs no briefing when (closed): (a) it touches no stable content, by the subjects a
//! write's briefing check reads (`brief::stable_subjects`), on that state; (b) `rdy import`
//! wrote it (`links.imported_by`); (c) the log holds it before the store's first change that
//! records a briefing (none yet: every change is before it); (d) it is a replay
//! (`links.replayed_from`) whose chain of sources, followed for at most [`MAX_REPLAY_STEPS`]
//! steps, reaches a change that (b) or (c) exempts (ruling task-8 F3; a longer chain, a missing
//! source or a cycle is not exempt); (e) it is rdy's own acceptance change, or a replay whose
//! chain of sources, followed as for (d), reaches one. Every other change with no briefing is
//! one `E_BRIEF_REQUIRED` issue, on its first stable subject. It stays in the version until it
//! is excluded, so the fix says so ([`BRIEFING_FIX`]).
//!
//! rdy's own writers record their briefing, except the acceptance change a landing writes: the
//! propose's key change and a resolve to the landed side brief themselves, as a repin does, and
//! a replay copies its source's.
//!
//! What makes a change an acceptance change for (e) is a landing record, which a write or a
//! propose cannot make ([`landing_acceptance`]): the record approved version V and names a final
//! version that follows V and holds V's changes and one more. That one change must also have the
//! shape of an acceptance ([`accepts_only`]). A landing's check and a pull's replay judge with
//! the record in hand ([`crate::readiness::Candidate::acceptance`]). A version in a view has no
//! record in hand, so the check looks among the landings that canon's chain and the `replaced/`
//! marks reach. It looks only for a change that would be refused and has the shape.

use crate::brief::{E_BRIEF_REQUIRED, stable_subjects};
use crate::error::RdyError;
use crate::write::{MoveTo, OpInput};
use crate::{Location, Materialized, ReadState};
use rdy_model::{Block, Change, FieldValue, Hash, LandingRecord, Op, Proposal, decision};
use rdy_schema::{Issue, Severity};
use rdy_store::{StoreError, StoreReader};
use std::collections::{BTreeMap, BTreeSet};

/// The fix of a stable change with no briefing (O3, ruling task-8 F2): the change stays in the
/// version until it is excluded.
pub const BRIEFING_FIX: &str =
    "exclude the change from the view, then brief the block and write it again";

/// The most `replayed_from` steps exemption (d) follows (ruling task-8 F3; a fixed bound).
pub const MAX_REPLAY_STEPS: usize = 64;

/// The check 1 issues of version `p`, whose changes are `changes` (see the module docs).
/// `acceptance` is the acceptance change of the landing the version is judged for, if it has one
/// in hand.
pub(crate) fn briefing_issues(
    st: &ReadState,
    p: &Proposal,
    changes: &[Change],
    acceptance: Option<Hash>,
) -> Result<Vec<Issue>, RdyError> {
    let reader = st.reader();
    // (c): no change records a briefing yet, so every change is before the first one
    let Some(first) = reader.first_briefed_change()? else {
        return Ok(vec![]);
    };
    let exempt = |c: &Change| -> Result<bool, RdyError> {
        Ok(c.links.imported_by.is_some() || reader.change_location(&c.id())? < first)
    };
    let mut canons = CanonChain::new(p.canon_at);
    let mut written: Option<Written> = None;
    let mut recorded: Option<BTreeSet<Hash>> = None;
    let mut issues = vec![];
    for (i, c) in changes.iter().enumerate() {
        if c.links.briefing.is_some() || exempt(c)? || replay_exempt(st, c, acceptance, &exempt)? {
            continue;
        }
        let canon = canons.before(st, reader.change_location(&c.id())?)?;
        let m = state_before(st, &mut written, canon, changes, i)?;
        let ops: Vec<OpInput> = c.ops.iter().map(|op| op_input(m, op)).collect();
        let stable = stable_subjects(st.pack(), m, &ops);
        let Some(first) = stable.first() else {
            continue;
        };
        if recorded_acceptance(st, c, &mut recorded)? {
            continue;
        }
        let ids: Vec<String> = stable.iter().map(ToString::to_string).collect();
        issues.push(Issue {
            severity: Severity::Error,
            code: E_BRIEF_REQUIRED,
            block: Some(first.clone()),
            message: format!(
                "change {} touches stable content ({}) and records no briefing",
                c.id().short(),
                ids.join(", ")
            ),
            fix: BRIEFING_FIX.into(),
        });
    }
    Ok(issues)
}

/// Exemptions (d) and (e) with the record in hand: whether `c` is `acceptance`, or a replay
/// whose chain of sources reaches, within [`MAX_REPLAY_STEPS`] steps, `acceptance` or a change
/// `exempt` exempts by (b) or (c). A missing source or a cycle ends the chain: not exempt.
/// With an `exempt` that exempts nothing, it tells whether `c` is `acceptance` or a replay of it.
pub(crate) fn replay_exempt(
    st: &ReadState,
    c: &Change,
    acceptance: Option<Hash>,
    mut exempt: impl FnMut(&Change) -> Result<bool, RdyError>,
) -> Result<bool, RdyError> {
    if acceptance == Some(c.id()) {
        return Ok(true);
    }
    let reader = st.reader();
    let mut seen: BTreeSet<Hash> = BTreeSet::new();
    let mut next = c.links.replayed_from;
    for _ in 0..MAX_REPLAY_STEPS {
        let Some(src) = next else {
            return Ok(false);
        };
        if !seen.insert(src) {
            return Ok(false);
        }
        if acceptance == Some(src) {
            return Ok(true);
        }
        let source = match reader.change(&src) {
            Ok(s) => s,
            Err(StoreError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if exempt(&source)? {
            return Ok(true);
        }
        next = source.links.replayed_from;
    }
    Ok(false)
}

/// Exemption (e) with no record in hand: whether `c`, or a source its chain reaches, is the
/// acceptance change of a landing that canon's chain or a `replaced/` mark reaches. `recorded`
/// holds those changes once they are read; they are read only when a change of `c`'s chain has
/// the shape of an acceptance.
fn recorded_acceptance(
    st: &ReadState,
    c: &Change,
    recorded: &mut Option<BTreeSet<Hash>>,
) -> Result<bool, RdyError> {
    let reader = st.reader();
    let mut shaped = vec![];
    let mut note = |c: &Change| -> Result<bool, RdyError> {
        if accepts_only(reader, c)? {
            shaped.push(c.id());
        }
        Ok(false)
    };
    note(c)?;
    replay_exempt(st, c, None, note)?;
    if shaped.is_empty() {
        return Ok(false);
    }
    if recorded.is_none() {
        let head: Vec<Hash> = st.canon_head().into_iter().collect();
        let mut named = BTreeSet::new();
        for l in crate::version::retained_landings(reader, &head)? {
            named.extend(landing_acceptance(reader, &reader.landing(&l)?)?);
        }
        *recorded = Some(named);
    }
    let named = recorded.as_ref().expect("set above");
    Ok(shaped.iter().any(|h| named.contains(h)))
}

/// The acceptance change that landing record `l` names (exemption (e)): `l` approved version V,
/// its own version F follows V, F's changes are V's and then one more, and that one has the
/// shape of an acceptance. None for every other record, and when `reader` does not hold V, F or
/// the change.
pub(crate) fn landing_acceptance(
    reader: &StoreReader,
    l: &LandingRecord,
) -> Result<Option<Hash>, RdyError> {
    let Some(v) = l.approved_version.filter(|v| *v != l.proposal) else {
        return Ok(None);
    };
    let (Some(approved), Some(fin)) = (
        held(reader.proposal(&v))?,
        held(reader.proposal(&l.proposal))?,
    ) else {
        return Ok(None);
    };
    let Some((last, rest)) = fin.changes.split_last() else {
        return Ok(None);
    };
    if fin.prev != Some(v) || rest != approved.changes {
        return Ok(None);
    }
    let Some(change) = held(reader.change(last))? else {
        return Ok(None);
    };
    Ok(accepts_only(reader, &change)?.then_some(*last))
}

/// A record the reader may not hold: none when it does not, and none when a removal erased its
/// content and no residue reads for it (`Redacted`), so that the walk over the retained
/// landings never fails the check of an unrelated version.
pub(crate) fn held<T>(read: Result<T, StoreError>) -> Result<Option<T>, RdyError> {
    match read {
        Ok(v) => Ok(Some(v)),
        Err(StoreError::NotFound(_) | StoreError::Redacted { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Whether `c` has the shape of an acceptance change: each op updates a block and changes, from
/// its base version, only what the landing projection and the landing's clock write
/// (`check/options.rs`, `gate.rs`): a proposed decision's `status` to accepted, with
/// `decided_at` and `options`; the `key`; the order key. A base that cannot be read has no
/// shape to match.
fn accepts_only(reader: &StoreReader, c: &Change) -> Result<bool, RdyError> {
    for op in &c.ops {
        let Op::Update { base, block } = op else {
            return Ok(false);
        };
        let Some(old) = held(reader.get_block(base))? else {
            return Ok(false);
        };
        let accepted = old.block_type == decision::DECISION
            && decision::status(&old) == Some(decision::DecisionStatus::Proposed)
            && decision::status(block) == Some(decision::DecisionStatus::Accepted);
        let may: &[&str] = if accepted {
            &["key", "status", "decided_at", "options"]
        } else {
            &["key"]
        };
        let mut want = old;
        want.order.clone_from(&block.order);
        for name in may {
            if let Some(v) = block.fields.get(*name) {
                want.fields.insert((*name).to_string(), v.clone());
            }
        }
        if want != *block {
            return Ok(false);
        }
    }
    Ok(!c.ops.is_empty())
}

/// Canon's landings from a version's `canon_at` back, read as far as a check needs them.
struct CanonChain {
    /// Each landing read so far with its place in the log, newest first; the last one's `prev`
    /// is `rest`.
    read: Vec<(Hash, Location)>,
    /// The landing before the last one read: `None` once the chain reaches the empty canon.
    rest: Option<Hash>,
}

impl CanonChain {
    fn new(canon_at: Option<Hash>) -> CanonChain {
        CanonChain {
            read: vec![],
            rest: canon_at,
        }
    }

    /// The newest landing of the chain that the log holds before `at` (`None`: the empty canon).
    fn before(&mut self, st: &ReadState, at: Location) -> Result<Option<Hash>, RdyError> {
        let reader = st.reader();
        loop {
            if let Some((h, _)) = self.read.iter().find(|(_, l)| *l < at) {
                return Ok(Some(*h));
            }
            let Some(h) = self.rest else {
                return Ok(None);
            };
            let l = reader.landing_location(&h)?;
            self.rest = reader.landing(&h)?.prev;
            self.read.push((h, l));
        }
    }
}

/// The state a change was last judged on: canon at `canon` with the version's first `next`
/// changes applied.
struct Written {
    canon: Option<Hash>,
    next: usize,
    m: Materialized,
}

/// The state change `i` of `changes` was written on: canon at landing `canon` (`None`: the empty
/// canon) plus `changes[..i]`, in order. `written` carries it from one change to the next, so a
/// run on one canon applies each change once.
fn state_before<'w>(
    st: &ReadState,
    written: &'w mut Option<Written>,
    canon: Option<Hash>,
    changes: &[Change],
    i: usize,
) -> Result<&'w Materialized, RdyError> {
    let reuse = written
        .as_ref()
        .is_some_and(|w| w.canon == canon && w.next <= i);
    if !reuse {
        let m = match super::canon_scope(st, canon) {
            Some(scope) => (*st.materialized(&scope)?).clone(),
            None => Materialized::default(),
        };
        *written = Some(Written { canon, next: 0, m });
    }
    let w = written.as_mut().expect("set above");
    for c in &changes[w.next..i] {
        w.m = w.m.with(&c.ops);
    }
    w.next = i;
    Ok(&w.m)
}

/// Stored op `op` as the write op whose subjects are its subjects on `m` (the canon before it):
/// a create under its parent, an update with the lifecycle and the parent it changes, a delete.
fn op_input(m: &Materialized, op: &Op) -> OpInput {
    match op {
        Op::Create { block } => OpInput::Create {
            block_type: block.block_type.clone(),
            id: Some(block.id.to_string()),
            parent: block.parent.as_ref().map(ToString::to_string),
            after: None,
            before: None,
            fields: BTreeMap::new(),
            body: String::new(),
            links: BTreeMap::new(),
        },
        Op::Update { block, .. } => {
            let old = m.get(&block.id);
            let (mut fields, mut unset) = (BTreeMap::new(), vec![]);
            if old.and_then(|o| lifecycle(o)) != lifecycle(block) {
                match lifecycle(block) {
                    Some(l) => {
                        fields.insert("lifecycle".to_string(), json_of(l));
                    }
                    None => unset.push("lifecycle".to_string()),
                }
            }
            let move_to = old.filter(|o| o.parent != block.parent).map(|_| MoveTo {
                parent: block.parent.as_ref().map(ToString::to_string),
                after: None,
                before: None,
            });
            OpInput::Update {
                id: block.id.to_string(),
                base: None,
                fields,
                unset,
                body: None,
                links: None,
                block_type: None,
                move_to,
            }
        }
        Op::Delete { id, .. } => OpInput::Delete {
            id: id.to_string(),
            base: None,
        },
    }
}

/// A block's own `lifecycle`, if it has one (a null value counts as none).
fn lifecycle(b: &Block) -> Option<&FieldValue> {
    b.fields
        .get("lifecycle")
        .filter(|v| **v != FieldValue::Null)
}

/// A lifecycle value as a write op gives it.
fn json_of(v: &FieldValue) -> serde_json::Value {
    match v.as_str() {
        Some(s) => serde_json::Value::String(s.to_string()),
        None => serde_json::Value::Null,
    }
}
