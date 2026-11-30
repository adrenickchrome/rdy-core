//! Change plans in the store (D-4JMPH, p-CST21, p-FQZ2K, p-ZDH29): one version of a change plan
//! is an object of kind `PLAN` (`rdy_model::plan::Plan`). The ref `plan/<view>` names the latest
//! version of the view's chain.
//!
//! # The chain
//!
//! A chain's first version has neither `stable` nor `prev`; each later one names the chain's
//! first version and its immediate predecessor, of the same view. A sealed version ends the
//! chain: nothing follows it. The proposal version a chain last bound ends it too when that
//! version lands with no seal (O6), also when answer-only versions follow the bound one: the
//! view's next unsealed version starts a new chain, and none continues the ended one. The
//! binding of a proposal version that follows a version with no bound plan (O19) starts a new
//! chain too, whatever chain the view holds. Answers are cumulative, sorted by full item hash,
//! one (the latest) per item: a later version keeps every item its predecessor answers, and may
//! replace an item's answer or add items. A landing's plans (its seal, and the binding of the
//! final version it lands) keep every item the approved version's binding answers instead: they
//! carry that binding's answers, not the answer-only versions' after it. Heads are
//! sorted and distinct by repo. An answer-only version has no `proposal`; a bound version names
//! the proposal version it was written with, in the same batch, and every bound proposal has one
//! unsealed version. A seal names its landing, in the same batch before it, and that landing's
//! landed proposal version (`seal.version`, which `proposal` repeats). An unbound proposal's
//! seal has no earlier chain version (`stable` and `prev` absent).
//!
//! # Writers
//!
//! Only the typed plan writer ([`Store::put_plan`], answer-only versions) and the typed proposal
//! and landing composition (`Store::plan_frames`) write `PLAN` and `plan/` refs in a project.
//! The public `put`, `write`, `seal` and `set_refs` refuse both. A validated ingest or take
//! keeps them. A holder holds `PLAN` objects and their tables, but no `plan/` ref.
//!
//! # The tables (p-CST21)
//!
//! Four derived tables, from the frames alone (the same batch-index path as every other entry):
//! landing → its seal; decision and landing position → the seal; block and cause → the latest
//! accepted deferral; proposal → its bound version. A deferral row holds its source (a seal's
//! deferred item with its accepting ANSWER, or a KeepSuspect ANSWER), its log position and the
//! first position at which a canonical TRANSITION cleared the pair. A later acceptance replaces
//! the row; a clear keeps it and marks it, and a reopening does not unmark it.
//!
//! # Damage (closed)
//!
//! A record that breaks a rule is `plan <hash>: <reason>`, with the reason one of
//! [`INVALID_FIELDS`], [`INVALID_CHAIN`], [`INVALID_PROPOSAL`], [`INVALID_SEAL`],
//! [`UNSORTED_ANSWERS`], [`UNSORTED_HEADS`], [`UNSORTED_DECISIONS`], [`UNSORTED_ITEMS`] and
//! [`DUPLICATE_LANDING_SEAL`]: `Refused` from a writer, `Decode` from fsck.
use crate::Store;
use crate::bounded::{self, RecordError};
use crate::error::StoreError;
use crate::holder::StoreMode;
use crate::index::IndexEntry;
use crate::kinds;
use crate::plan_record::{self, FoldError, PlanRecord};
use crate::redaction::StoredFrame;
use crate::segment::{HEADER as FRAME_HEADER, Location};
use crate::store::{Frames, StoreReader};
use crate::transition::{SuspectMoveV1, SuspectTarget, TransitionsV1};
use rdy_model::engine_fields::MAX_REASON_CHARS;
use rdy_model::plan::{
    MAX_PLAN_ANSWERS, MAX_PLAN_BYTES, MAX_SEALED_ITEMS, Plan, PlanAct, PlanKind, PlanOutcome,
    item_hash, outcome_allowed_in, valid_git_hash,
};
use rdy_model::{Answer, AnswerAct, BlockId, Hash, LandingRecord, Proposal};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub use crate::state::{
    PreparedProposal, ProposeRequest, Proposed, ReaffirmProposeRequest, ViewReads,
};

/// The ref prefix of change plans: `plan/<view>` names the view's latest plan version.
pub const PLAN_REF: &str = "plan/";

/// The ref of `view`'s latest plan version: `plan/<view>`.
pub fn plan_ref(view: &str) -> String {
    format!("{PLAN_REF}{view}")
}

/// The refusal of a `PLAN` frame outside the plan writers.
pub const PLAN_WRITER_ONLY: &str = "PLAN is written only by the plan writer";
/// The refusal of a `plan/` ref outside the plan writers.
pub const PLAN_REFS_WRITER_ONLY: &str = "plan refs are written only by the plan writer";

/// A field breaks its own rule: a text length, an enum combination, a git hash, a list bound.
pub const INVALID_FIELDS: &str = "invalid fields";
/// `stable` and `prev` do not name the chain this version follows, or the version drops an
/// item that its predecessor answers.
pub const INVALID_CHAIN: &str = "invalid chain";
/// The bound proposal is not a proposal of this view in this batch, or another version binds it.
pub const INVALID_PROPOSAL: &str = "invalid proposal";
/// The seal does not name its landing, its landed version or its accepting answers, or an item
/// has an outcome its kind and edge cannot have in the record's encoding
/// (`rdy_model::plan::outcome_allowed_in`).
pub const INVALID_SEAL: &str = "invalid seal";
pub const UNSORTED_ANSWERS: &str = "unsorted answers";
pub const UNSORTED_HEADS: &str = "unsorted heads";
pub const UNSORTED_DECISIONS: &str = "unsorted decisions";
pub const UNSORTED_ITEMS: &str = "unsorted items";
/// A second seal of one landing.
pub const DUPLICATE_LANDING_SEAL: &str = "duplicate landing seal";

/// The most decisions one seal names.
pub const MAX_SEAL_DECISIONS: usize = 100_000;
/// The most heads one version records.
pub const MAX_PLAN_HEADS: usize = 100_000;
/// The most bytes of a view name, a head's repo, a sealed item's subject or its edge.
pub const MAX_PLAN_NAME_BYTES: usize = 4096;
/// The most (block, cause) pairs one [`StoreReader::accepted_deferrals`] call reads.
pub const MAX_DEFERRAL_PAIRS: usize = 100_000;

/// The text of the rule that plan `h` breaks: `plan <h>: <reason>`.
pub fn damage(h: &Hash, reason: &str) -> String {
    format!("plan {h}: {reason}")
}

fn refused(h: &Hash, reason: &str) -> StoreError {
    StoreError::Refused(damage(h, reason))
}

/// The plan `payload` holds: the bounded decoder's record (HA1's limits and refusals), and
/// exactly its own canonical encoding (`Decode` otherwise), so a plan's hash is its id.
pub fn decode_plan(payload: &[u8]) -> Result<Plan, RecordError> {
    if payload.len() > MAX_PLAN_BYTES {
        return Err(RecordError::Limit {
            name: bounded::RECORD_BYTES,
            maximum: MAX_PLAN_BYTES as u64,
        });
    }
    let p: Plan = bounded::decode(payload)?;
    if !bounded::encodes_as(&p, payload) {
        return Err(RecordError::Decode);
    }
    Ok(p)
}

/// Refuses a `PLAN` frame and a `plan/` ref among `items`: the public writers' rule.
pub(crate) fn refuse_plan_writes(items: &[(u8, Vec<u8>)]) -> Result<(), StoreError> {
    for (kind, payload) in items {
        if crate::codec::logical_kind(*kind) == kinds::PLAN {
            return Err(StoreError::Refused(PLAN_WRITER_ONLY.into()));
        }
        if *kind == kinds::REF_UPDATE
            && crate::holder::decode_ref(payload).is_some_and(|u| u.name.starts_with(PLAN_REF))
        {
            return Err(StoreError::Refused(PLAN_REFS_WRITER_ONLY.into()));
        }
    }
    Ok(())
}

/// Whether `keys` is strictly ascending: sorted and distinct.
fn ascending<T: Ord>(keys: impl IntoIterator<Item = T>) -> bool {
    let mut prev: Option<T> = None;
    for k in keys {
        if prev.as_ref().is_some_and(|p| *p >= k) {
            return false;
        }
        prev = Some(k);
    }
    true
}

/// A trimmed text of 1 to [`MAX_REASON_CHARS`] Unicode scalar values.
pub(crate) fn valid_reason(s: &str) -> bool {
    let chars = s.chars().count();
    s.trim() == s && (1..=MAX_REASON_CHARS).contains(&chars)
}

/// A name of 1 to [`MAX_PLAN_NAME_BYTES`] bytes.
fn valid_name(s: &str) -> bool {
    (1..=MAX_PLAN_NAME_BYTES).contains(&s.len())
}

/// The rule of the record `p` breaks by itself, if any: its fields, its lists' order and the
/// shape of its chain and seal. The one list that the writers, fsck and the sync batch check
/// apply. A stored read is held to its own encoding's outcome rules
/// (`rdy_model::plan::outcome_allowed_in`); a value with no stored identity to the encoding of a
/// new version, [`rdy_model::encoding::PLAN_NEIGHBOR_ENCODING`].
pub(crate) fn invalid_record(p: &Plan) -> Option<&'static str> {
    let encoding = p
        .read_identity
        .map_or(rdy_model::encoding::PLAN_NEIGHBOR_ENCODING, |i| i.version);
    invalid_record_in(p, encoding)
}

/// [`invalid_record`] of `p` as a PLAN of encoding `encoding`.
pub(crate) fn invalid_record_in(p: &Plan, encoding: u16) -> Option<&'static str> {
    if !valid_name(&p.view)
        || p.answers.len() > MAX_PLAN_ANSWERS
        || p.heads.len() > MAX_PLAN_HEADS
        || !p.answers.iter().all(|a| match a.act {
            PlanAct::Confirm | PlanAct::Defer | PlanAct::Dismiss => {
                a.reason.as_deref().is_some_and(valid_reason)
            }
            PlanAct::Done => a.reason.is_none(),
        })
        || !p
            .heads
            .iter()
            .all(|h| valid_name(&h.repo) && h.head.as_deref().is_none_or(valid_git_hash))
    {
        return Some(INVALID_FIELDS);
    }
    if let Some(seal) = &p.seal {
        let code = |k: PlanKind| k == PlanKind::UpdateImplementation;
        if seal.decisions.len() > MAX_SEAL_DECISIONS
            || seal.items.len() > MAX_SEALED_ITEMS
            || !seal
                .items
                .iter()
                .all(|i| valid_name(&i.subject) && valid_name(&i.edge))
        {
            return Some(INVALID_FIELDS);
        }
        if !ascending(seal.decisions.iter()) {
            return Some(UNSORTED_DECISIONS);
        }
        if !ascending(seal.items.iter().map(|i| i.id)) {
            return Some(UNSORTED_ITEMS);
        }
        // a tension item's subject is the tension's id, 64 lower-case hex digits (O5)
        let tension_id = |i: &rdy_model::plan::SealedItem| {
            i.kind == PlanKind::Tension
                && i.subject.len() == 64
                && i.subject
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };
        let item_ok = |i: &rdy_model::plan::SealedItem| {
            i.id == item_hash(&i.cause, &i.subject, i.kind)
                && (code(i.kind) || BlockId::is_valid(&i.subject) || tension_id(i))
                && outcome_allowed_in(encoding, i.kind, &i.edge, i.outcome)
                && (i.answer.is_none() || (i.outcome == PlanOutcome::Deferred && !code(i.kind)))
        };
        if p.proposal != Some(seal.version) || !seal.items.iter().all(item_ok) {
            return Some(INVALID_SEAL);
        }
    }
    if !ascending(p.answers.iter().map(|a| a.item)) {
        return Some(UNSORTED_ANSWERS);
    }
    if !ascending(p.heads.iter().map(|h| h.repo.as_str())) {
        return Some(UNSORTED_HEADS);
    }
    if p.stable.is_some() != p.prev.is_some() {
        return Some(INVALID_CHAIN);
    }
    None
}

/// Where an object a plan names stands, as a check of the plan sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// Earlier in the plan's own batch.
    Batch,
    /// In the log before the plan's batch.
    Log,
    /// Neither.
    Missing,
}

/// What a check of one plan reads around it: the writers' view of a batch being prepared, or
/// fsck's view of the log at the plan's frame.
pub(crate) trait PlanLookup {
    /// Where the object of `kind` and hash `h` stands.
    fn place(&self, kind: u8, h: &Hash) -> Result<Place, StoreError>;
    /// The encoding and body of an object [`PlanLookup::place`] found: its payload, less a
    /// versioned record's version (`crate::codec`).
    fn read(&self, kind: u8, h: &Hash) -> Result<(u16, Vec<u8>), StoreError>;
    /// The latest plan version of `view` before this one, if any.
    fn latest(&self, view: &str) -> Result<Option<Hash>, StoreError>;
    /// The unsealed version bound to proposal `p` before this one, if any.
    fn bound(&self, p: &Hash) -> Result<Option<Hash>, StoreError>;
    /// The seal of landing `l` before this one, if any.
    fn sealed(&self, l: &Hash) -> Result<Option<Hash>, StoreError>;
    /// Whether a change of proposal version `p` landed before this plan (O6). Only a project's
    /// new-chain rule asks, so a holder's lookups answer `false`.
    fn landed(&self, _p: &Hash) -> Result<bool, StoreError> {
        Ok(false)
    }
    /// The landing of proposal version `p` before this plan: in its own batch, or (a holder)
    /// before it in the log. Only a landing's plans ask (the binding of its final version).
    fn landing_here(&self, p: &Hash) -> Result<Option<Hash>, StoreError>;
    /// Whether the store is a holder: its chains and seals arrive by take, with no view.
    fn holder(&self) -> bool;
    /// Whether the store holds the object of `kind` and hash `h` anywhere in its log, later
    /// records included: a full check asks it of a carried plan's frontier links, which a
    /// history's later batches bring (D-4PV25). Only the store's check answers true.
    fn held_anywhere(&self, _kind: u8, _h: &Hash) -> Result<bool, StoreError> {
        Ok(false)
    }
}

/// The typed record of `kind` that `look` reads; None when it does not decode.
fn typed<T: serde::de::DeserializeOwned + 'static>(
    look: &dyn PlanLookup,
    kind: u8,
    h: &Hash,
) -> Result<Option<T>, StoreError> {
    match look.read(kind, h) {
        Ok((version, body)) => Ok(crate::codec::decode_bounded_split::<T>(
            &crate::codec::ObjectBytes {
                kind,
                version,
                body: &body,
            },
        )
        .ok()),
        Err(StoreError::Redacted { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The PLAN frames `look` reads, as the plan fold reads them (`crate::plan_record`): a missing
/// one is None.
fn frames_of(look: &dyn PlanLookup) -> impl Fn(&Hash) -> PlanFrame + '_ {
    move |h| match look.read(kinds::PLAN, h) {
        Ok(v) => Ok(Some(v)),
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// One PLAN frame read: its encoding and body, None when there is none.
type PlanFrame = Result<Option<(u16, Vec<u8>)>, StoreError>;

/// The plan version `h` that `look` reads, hydrated (`plan_record::fold`); None when it is
/// missing, does not decode or breaks its chain rule (the walk that asks ends there).
fn hydrate(look: &dyn PlanLookup, h: &Hash) -> Result<Option<Plan>, StoreError> {
    match plan_record::fold(h, &frames_of(look)) {
        Ok(p) => Ok(Some(p)),
        Err(FoldError::Broken { .. }) | Err(FoldError::Store(StoreError::NotFound(_))) => Ok(None),
        Err(FoldError::Store(e)) => Err(e),
    }
}

/// The plan version `h` that `look` reads, hydrated for a record check: a broken chain or a
/// missing predecessor is `invalid chain` (a missing record is a broken chain here, as the
/// record itself was found), any other read error the lookup's own.
pub(crate) fn hydrate_for_check(h: &Hash, look: &dyn PlanLookup) -> Result<Plan, FoldError> {
    match plan_record::fold(h, &frames_of(look)) {
        Err(FoldError::Store(StoreError::NotFound(_))) => Err(FoldError::Broken {
            plan: *h,
            reason: INVALID_CHAIN,
        }),
        r => r,
    }
}

/// The proposal version that the chain with a version whose `proposal` and `prev` are given last
/// bound: the `proposal` of the newest version from it back through `prev` that names one (a
/// seal names its landed version), or `None` when no version of the chain does. `read` gives
/// the frames; a missing one, or one that does not decode, ends the walk. The walk reads the
/// metadata of each answer-only version after the last bound one, each frame once, and no more.
fn last_bound(
    proposal: Option<Hash>,
    prev: Option<Hash>,
    read: &plan_record::ReadFrame<'_>,
) -> Result<Option<Hash>, StoreError> {
    let (mut proposal, mut prev) = (proposal, prev);
    while proposal.is_none() {
        let Some(at) = prev else {
            return Ok(None);
        };
        let Some(r) = plan_record::meta(&at, read)? else {
            return Ok(None);
        };
        (proposal, prev) = (r.proposal(), r.prev());
    }
    Ok(proposal)
}

/// Whether the chain whose latest version is sealed (`sealed`) or names `proposal` and `prev`
/// has ended (O6): it is sealed, or the proposal version its chain last bound landed (before the
/// plan being checked) without a seal, also when answer-only versions follow the bound one. It
/// reads metadata only.
fn chain_ended(
    look: &dyn PlanLookup,
    sealed: bool,
    proposal: Option<Hash>,
    prev: Option<Hash>,
) -> Result<bool, StoreError> {
    if sealed {
        return Ok(true);
    }
    match last_bound(proposal, prev, &frames_of(look))? {
        Some(v) => look.landed(&v),
        None => Ok(false),
    }
}

/// The binding of the version a landing approved, when `p` is one of that landing's plans (its
/// seal, or the binding of the final version it lands) and the chain before `p` holds it: the
/// newest version from `q` (`p`'s predecessor) back through `prev` that names a proposal other
/// than the final version, when it binds the approved version. A landing's plans carry that
/// binding's answers, not answers the view recorded after it (D-4JMPH, p-8D6ES). `None`: `p` is
/// no landing's plan, or no such binding precedes it. The walk reads the metadata of the
/// answer-only versions after the binding, as `last_bound` does, and hydrates only the binding
/// it selects (`q` itself, the hydrated version `q_hash`, needs no fold).
fn approved_binding(
    look: &dyn PlanLookup,
    p: &Plan,
    q_hash: Hash,
    q: &Plan,
) -> Result<Option<Plan>, StoreError> {
    let landing = match (&p.seal, p.proposal) {
        (Some(seal), _) => Some(seal.landing),
        (None, Some(v)) => look.landing_here(&v)?,
        (None, None) => None,
    };
    let Some(l) = landing else {
        return Ok(None);
    };
    let Some(landed) = typed::<LandingRecord>(look, kinds::LANDING, &l)? else {
        return Ok(None);
    };
    let approved = landed.approved_version.unwrap_or(landed.proposal);
    let read = frames_of(look);
    let (mut at, mut proposal, mut sealed, mut prev) =
        (q_hash, q.proposal, q.seal.is_some(), q.prev);
    loop {
        match proposal {
            Some(v) if v == approved => {
                if sealed {
                    return Ok(None);
                }
                if at == q_hash {
                    return Ok(Some(q.clone()));
                }
                return hydrate(look, &at);
            }
            // the binding of the final version, earlier in the landing's batch
            Some(v) if v == landed.proposal => {}
            Some(_) => return Ok(None),
            None => {}
        }
        let Some(h) = prev else {
            return Ok(None);
        };
        let Some(r) = plan_record::meta(&h, &read)? else {
            return Ok(None);
        };
        (at, proposal, sealed, prev) = (h, r.proposal(), r.seal().is_some(), r.prev());
    }
}

/// Whether `p` binds a proposal version that follows a version with no bound plan (O19,
/// p-AEYTC): its binding is the first of a chain, whatever chain the view holds.
fn binds_after_unbound(look: &dyn PlanLookup, p: &Plan) -> Result<bool, StoreError> {
    let (None, Some(v)) = (&p.seal, p.proposal) else {
        return Ok(false);
    };
    let Some(version) = typed::<Proposal>(look, kinds::PROPOSAL, &v)? else {
        return Ok(false);
    };
    let Some(prev) = version.prev else {
        return Ok(false);
    };
    if look.place(kinds::PROPOSAL, &prev)? == Place::Missing {
        return Ok(false);
    }
    Ok(look.bound(&prev)?.is_none())
}

/// The rule plan `h` (the record `p`) breaks against what `look` reads, if any: its chain, its
/// bound proposal and its seal. A project needs a bound proposal and a seal's landing in the
/// plan's own batch, and its chain to continue the view's latest version; a holder needs them
/// in the plan's batch or before it.
pub(crate) fn invalid_context(
    h: &Hash,
    p: &Plan,
    look: &dyn PlanLookup,
) -> Result<Option<&'static str>, StoreError> {
    invalid_context_deferring(h, p, look, None)
}

/// A PLAN of the carried chain of a history ref's frontier (the closed state link table,
/// D-4PV25): the root's sealed PLAN, or a record of its `prev` chain back to and including the
/// nearest Full record. Its frontier links may be absent while the history is incomplete: its
/// `proposal` and `seal.version`, and the Full record's own `prev`. Every other rule, and each
/// frontier link that is held, is checked as for any plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CarriedPlan {
    /// Whether the record is the chain's Full record (a whole version), whose own `prev` is a
    /// frontier link; a delta's `prev` is never absent.
    pub(crate) full: bool,
    /// Whether the full rule holds (a complete history ref, or the full check of
    /// `StoreReader::full_history_reader`): no link is deferred, and each frontier link must
    /// be held, in the log before the plan or in the history's later batches, and keep its
    /// rules.
    pub(crate) full_check: bool,
}

/// Where a carried plan's frontier link stands ([`invalid_context_deferring`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Link {
    /// Held where the ordinary rule reads it, or (a full check) in a later batch.
    Held,
    /// Absent while the history is incomplete: deferred to the full check.
    Deferred,
    /// Absent where a record must hold it.
    Missing,
}

/// [`invalid_context`] of plan `p`, with the frontier links of `carried` deferred when it is a
/// record of the carried chain ([`CarriedPlan`]).
pub(crate) fn invalid_context_deferring(
    h: &Hash,
    p: &Plan,
    look: &dyn PlanLookup,
    carried: Option<CarriedPlan>,
) -> Result<Option<&'static str>, StoreError> {
    let holder = look.holder();
    let here = |place: Place| match place {
        Place::Batch => true,
        Place::Log => holder,
        Place::Missing => false,
    };
    // a frontier link of the carried chain: held as the ordinary rule reads it; else
    // deferred while the history is incomplete, or, in the full check, held in a later batch
    // of the history (then checked as held) or missing
    let link = |kind: u8, h: &Hash, ordinary: bool| -> Result<Link, StoreError> {
        if ordinary {
            return Ok(Link::Held);
        }
        Ok(match carried {
            Some(c) if c.full_check && look.held_anywhere(kind, h)? => Link::Held,
            Some(c) if !c.full_check && look.place(kind, h)? == Place::Missing => Link::Deferred,
            _ => Link::Missing,
        })
    };
    // the carried chain's Full record: its own `prev` is a frontier link
    let frontier_prev = carried.is_some_and(|c| c.full);
    match p.prev {
        Some(prev)
            if frontier_prev
                && link(
                    kinds::PLAN,
                    &prev,
                    look.place(kinds::PLAN, &prev)? != Place::Missing,
                )? == Link::Deferred => {}
        Some(prev) => {
            let ordinary = look.place(kinds::PLAN, &prev)? != Place::Missing;
            let held = if frontier_prev {
                link(kinds::PLAN, &prev, ordinary)? == Link::Held
            } else {
                ordinary
            };
            if !held {
                return Ok(Some(INVALID_CHAIN));
            }
            let Some(q) = hydrate(look, &prev)? else {
                return Ok(Some(INVALID_CHAIN));
            };
            // answers are cumulative: each of the predecessor's items keeps an answer (its act
            // and reason may be replaced); `p.answers` is sorted by item (`invalid_record`). A
            // landing's plans keep each item of the approved version's binding instead: an
            // answer the view recorded after that propose is not the version's
            let keeps = |item: &Hash| p.answers.binary_search_by(|a| a.item.cmp(item)).is_ok();
            let anchor = approved_binding(look, p, prev, &q)?;
            let kept = &anchor.as_ref().unwrap_or(&q).answers;
            if q.view != p.view
                || q.seal.is_some()
                || p.stable != Some(q.stable.unwrap_or(prev))
                || !kept.iter().all(|a| keeps(&a.item))
                || (!holder && look.latest(&p.view)? != Some(prev))
            {
                return Ok(Some(INVALID_CHAIN));
            }
            // the binding of a version that follows an unbound one starts a chain (O19)
            if !holder && binds_after_unbound(look, p)? {
                return Ok(Some(INVALID_CHAIN));
            }
            // an unsealed version never continues a chain whose last bound proposal landed
            // without a seal (O6): the view's next version starts a chain
            if !holder
                && p.seal.is_none()
                && chain_ended(look, q.seal.is_some(), q.proposal, q.prev)?
            {
                return Ok(Some(INVALID_CHAIN));
            }
        }
        // a new chain: an unsealed version starts one only where no live chain stands (the
        // latest version is sealed, or the proposal its chain last bound landed without a
        // seal, O6), or when it binds a version that follows an unbound one (O19); an unbound
        // proposal's seal names no chain at all
        None if p.seal.is_none() && !holder && !binds_after_unbound(look, p)? => {
            if let Some(l) = look.latest(&p.view)? {
                let q = plan_record::meta(&l, &frames_of(look))?;
                let ended = match q {
                    Some(q) => chain_ended(look, q.seal().is_some(), q.proposal(), q.prev())?,
                    None => false,
                };
                if !ended {
                    return Ok(Some(INVALID_CHAIN));
                }
            }
        }
        None => {}
    }
    if let Some(seal) = &p.seal {
        if !here(look.place(kinds::LANDING, &seal.landing)?) {
            return Ok(Some(INVALID_SEAL));
        }
        let landed = typed::<LandingRecord>(look, kinds::LANDING, &seal.landing)?;
        let ordinary = look.place(kinds::PROPOSAL, &seal.version)? != Place::Missing;
        if landed.is_none_or(|l| l.proposal != seal.version)
            || link(kinds::PROPOSAL, &seal.version, ordinary)? == Link::Missing
        {
            return Ok(Some(INVALID_SEAL));
        }
        for a in seal.items.iter().filter_map(|i| i.answer.as_ref()) {
            if look.place(kinds::ANSWER, a)? == Place::Missing {
                return Ok(Some(INVALID_SEAL));
            }
            let answer = typed::<Answer>(look, kinds::ANSWER, a)?;
            if answer.is_none_or(|a| a.act != AnswerAct::AcceptDeferrals) {
                return Ok(Some(INVALID_SEAL));
            }
        }
        if let Some(other) = look.sealed(&seal.landing)?
            && !(holder && other == *h)
        {
            return Ok(Some(DUPLICATE_LANDING_SEAL));
        }
    } else if let Some(prop) = p.proposal {
        // a carried record's bound proposal behind the frontier: its view is the full check's
        let ordinary = here(look.place(kinds::PROPOSAL, &prop)?);
        match link(kinds::PROPOSAL, &prop, ordinary)? {
            Link::Deferred => {}
            Link::Missing => return Ok(Some(INVALID_PROPOSAL)),
            Link::Held => {
                let version = typed::<Proposal>(look, kinds::PROPOSAL, &prop)?;
                if version.is_none_or(|v| v.view != p.view) {
                    return Ok(Some(INVALID_PROPOSAL));
                }
            }
        }
        if let Some(other) = look.bound(&prop)?
            && other != *h
        {
            return Ok(Some(INVALID_PROPOSAL));
        }
    }
    Ok(None)
}

// -------------------------------------------------------------------------------------------
// the tables' rows

/// The source of an accepted deferral (p-CST21): pointers into the log, never copied text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcceptedDeferral {
    /// A seal's deferred item: the sealed PLAN, the item's full hash (its cumulative
    /// `PlanAnswer` is in that PLAN), the ANSWER that accepted the deferral, and the seal's log
    /// position.
    Plan {
        seal: Hash,
        item: Hash,
        answer: Hash,
        at: Location,
    },
    /// A person's KeepSuspect ANSWER and its log position.
    KeepSuspect { answer: Hash, at: Location },
}

impl AcceptedDeferral {
    /// The log position of the source.
    pub fn at(&self) -> Location {
        match self {
            AcceptedDeferral::Plan { at, .. } | AcceptedDeferral::KeepSuspect { at, .. } => *at,
        }
    }
}

/// One row of the deferral table: the latest acceptance of a (block, cause) pair and the first
/// position at which a TRANSITION cleared the pair after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeferralRow {
    pub(crate) source: AcceptedDeferral,
    pub(crate) cleared: Option<Location>,
}

/// The reducer of the deferral rows, which the index's apply and every fold use: an acceptance
/// replaces the row and its clear; a clear marks a row once and creates none.
pub(crate) fn reduce(row: Option<DeferralRow>, e: &IndexEntry) -> Option<DeferralRow> {
    match e {
        IndexEntry::DeferralAccept { source, .. } => Some(DeferralRow {
            source: *source,
            cleared: None,
        }),
        IndexEntry::DeferralClear { at, .. } => row.map(|r| DeferralRow {
            cleared: r.cleared.or(Some(*at)),
            ..r
        }),
        _ => row,
    }
}

/// The (block, cause) pair a deferral entry moves.
pub(crate) fn pair_of(e: &IndexEntry) -> Option<(&BlockId, &BlockId)> {
    match e {
        IndexEntry::DeferralAccept { block, cause, .. }
        | IndexEntry::DeferralClear { block, cause, .. } => Some((block, cause)),
        _ => None,
    }
}

/// What the plan entries of a frame read about earlier objects: the store, and the frames of
/// the batch being indexed (see [`Resolver`]).
pub(crate) trait Held {
    /// The block id of BLOCK version `v` that the store's index holds; None when it holds none.
    fn block_id(&self, v: &Hash) -> Result<Option<BlockId>, StoreError>;
    /// The block id of the BLOCK frame at `loc` (version `v`), which the index may not hold yet.
    fn block_id_at(&self, loc: Location, v: &Hash) -> Result<Option<BlockId>, StoreError>;
    /// Where the index holds LANDING `l`.
    fn landing_at(&self, l: &Hash) -> Result<Option<Location>, StoreError>;
}

impl Held for StoreReader {
    fn block_id(&self, v: &Hash) -> Result<Option<BlockId>, StoreError> {
        if !self.has_kind(kinds::BLOCK, v)? {
            return Ok(None);
        }
        Ok(Some(self.get_block(v)?.id))
    }

    fn block_id_at(&self, loc: Location, v: &Hash) -> Result<Option<BlockId>, StoreError> {
        match self.segments().read_hashed(loc) {
            Ok((raw, found, payload))
                if found == *v && crate::codec::logical_kind(raw) == kinds::BLOCK =>
            {
                Ok(
                    crate::codec::decode_record::<rdy_model::Block>(raw, &payload)
                        .ok()
                        .map(|b| b.id),
                )
            }
            // a frame the walk did not hand out (a removed payload): its stub has the id
            _ => self.block_id(v),
        }
    }

    fn landing_at(&self, l: &Hash) -> Result<Option<Location>, StoreError> {
        self.index().typed(kinds::LANDING, l)
    }
}

/// A [`Held`] that holds nothing: for a pass that only checks that frames decode.
pub(crate) struct NoneHeld;

impl Held for NoneHeld {
    fn block_id(&self, _: &Hash) -> Result<Option<BlockId>, StoreError> {
        Ok(None)
    }
    fn block_id_at(&self, _: Location, _: &Hash) -> Result<Option<BlockId>, StoreError> {
        Ok(None)
    }
    fn landing_at(&self, _: &Hash) -> Result<Option<Location>, StoreError> {
        Ok(None)
    }
}

/// The resolver of one index pass (p-CST21: no second store walk): the store, through `held`,
/// and the BLOCK and LANDING frames already seen in this pass that the index does not hold yet.
/// Its buffers grow by fallible reservation, one entry per frame of the pass.
///
/// A lookup that finds neither is marked with the hash it looked for
/// ([`Resolver::take_missed`]): a batch may hold a record before the BLOCK or LANDING it names
/// (a hub's move writes a push in its file order), so the pass keeps that frame until the
/// object comes ([`BatchRedo`]).
pub(crate) struct Resolver<'a> {
    held: &'a dyn Held,
    blocks: HashMap<Hash, Location>,
    landings: HashMap<Hash, Location>,
    missed: Cell<Option<Hash>>,
}

impl<'a> Resolver<'a> {
    pub(crate) fn new(held: &'a dyn Held) -> Resolver<'a> {
        Resolver {
            held,
            blocks: HashMap::new(),
            landings: HashMap::new(),
            missed: Cell::new(None),
        }
    }

    /// The first hash a lookup missed since the last call.
    pub(crate) fn take_missed(&self) -> Option<Hash> {
        self.missed.take()
    }

    fn miss(&self, h: &Hash) {
        if self.missed.get().is_none() {
            self.missed.set(Some(*h));
        }
    }

    /// Notes the frame of `kind` and `hash` at `loc`, once its entries are taken.
    pub(crate) fn note(&mut self, kind: u8, hash: Hash, loc: Location) -> Result<(), StoreError> {
        let map = match kind {
            kinds::BLOCK => &mut self.blocks,
            kinds::LANDING => &mut self.landings,
            _ => return Ok(()),
        };
        map.try_reserve(1)
            .map_err(|_| StoreError::Refused("the plan index pass could not grow".into()))?;
        map.entry(hash).or_insert(loc);
        Ok(())
    }

    /// Forgets the frames seen: the index now holds them.
    pub(crate) fn clear(&mut self) {
        self.blocks.clear();
        self.landings.clear();
    }

    fn block_id(&self, v: &Hash) -> Result<Option<BlockId>, StoreError> {
        let id = match self.blocks.get(v) {
            Some(loc) => self.held.block_id_at(*loc, v),
            None => self.held.block_id(v),
        }?;
        if id.is_none() {
            self.miss(v);
        }
        Ok(id)
    }

    fn landing_at(&self, l: &Hash) -> Result<Option<Location>, StoreError> {
        let at = match self.landings.get(l) {
            Some(loc) => Ok(Some(*loc)),
            None => self.held.landing_at(l),
        }?;
        if at.is_none() {
            self.miss(l);
        }
        Ok(at)
    }
}

/// A [`Held`] over a store's index that holds only what stands before `start`, the batch
/// being walked: fsck and the deferral fold read a batch as its append did, when the index
/// held the batches before it and the resolver the batch's frames before each one.
pub(crate) struct HeldBefore<'a> {
    reader: &'a StoreReader,
    pub(crate) start: Cell<Location>,
}

impl<'a> HeldBefore<'a> {
    pub(crate) fn new(reader: &'a StoreReader) -> HeldBefore<'a> {
        HeldBefore {
            reader,
            start: Cell::new(Location {
                segment: 0,
                offset: 0,
            }),
        }
    }

    fn before(&self, kind: u8, h: &Hash) -> Result<bool, StoreError> {
        Ok(self
            .reader
            .index()
            .typed(kind, h)?
            .is_some_and(|at| at < self.start.get()))
    }
}

impl Held for HeldBefore<'_> {
    fn block_id(&self, v: &Hash) -> Result<Option<BlockId>, StoreError> {
        if !self.before(kinds::BLOCK, v)? {
            return Ok(None);
        }
        self.reader.block_id(v)
    }

    fn block_id_at(&self, loc: Location, v: &Hash) -> Result<Option<BlockId>, StoreError> {
        self.reader.block_id_at(loc, v)
    }

    fn landing_at(&self, l: &Hash) -> Result<Option<Location>, StoreError> {
        Ok(self
            .reader
            .index()
            .typed(kinds::LANDING, l)?
            .filter(|at| *at < self.start.get()))
    }
}

/// The frames of one batch whose rows a [`Resolver`] lookup missed, each kept with the hash it
/// waits for. A kept frame gives no rows where it stands; it is derived again just after the
/// BLOCK or LANDING it waits for is noted, and its rows go there ([`BatchRedo::on_noted`]); one
/// whose object never comes is derived at the batch's end ([`BatchRedo::finish`]). The rule
/// reads the frames in log order only, so append, replay, fsck and the deferral fold give the
/// same rows in the same order, and only the frames still waiting are held.
#[derive(Default)]
pub(crate) struct BatchRedo {
    kept: BTreeMap<u64, RedoFrame>,
    waits: HashMap<Hash, Vec<u64>>,
    next: u64,
}

struct RedoFrame {
    kind: u8,
    hash: Hash,
    loc: Location,
    payload: Vec<u8>,
    checked: Option<u64>,
}

/// One frame a [`BatchRedo`] derives again: its kind, hash, position, payload and checked index
/// link count, as it was first derived.
pub(crate) struct Redone<'a> {
    pub(crate) kind: u8,
    pub(crate) hash: Hash,
    pub(crate) loc: Location,
    pub(crate) payload: &'a [u8],
    pub(crate) checked: Option<u64>,
}

impl RedoFrame {
    fn redone(&self) -> Redone<'_> {
        Redone {
            kind: self.kind,
            hash: self.hash,
            loc: self.loc,
            payload: &self.payload,
            checked: self.checked,
        }
    }
}

/// The derivation of one kept frame against the pass's resolver.
pub(crate) type Derive<'d> =
    &'d dyn Fn(&Resolver<'_>, Redone<'_>) -> Result<Vec<IndexEntry>, StoreError>;

fn grow() -> StoreError {
    StoreError::Refused("the plan index pass could not grow".into())
}

impl BatchRedo {
    /// Whether a kept frame still waits: a pass may not mark its rows indexed past it.
    pub(crate) fn waiting(&self) -> bool {
        !self.kept.is_empty()
    }

    /// The rows `es` of the frame just derived by `r`, put on `out`; or, when one of `r`'s
    /// lookups missed, none, and the frame is kept until the object it looked for comes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn take(
        &mut self,
        r: &Resolver<'_>,
        es: Vec<IndexEntry>,
        out: &mut Vec<IndexEntry>,
        kind: u8,
        hash: Hash,
        loc: Location,
        payload: &[u8],
        checked: Option<u64>,
    ) -> Result<(), StoreError> {
        let Some(missed) = r.take_missed() else {
            out.try_reserve(es.len()).map_err(|_| grow())?;
            out.extend(es);
            return Ok(());
        };
        let mut copy = Vec::new();
        copy.try_reserve_exact(payload.len()).map_err(|_| grow())?;
        copy.extend_from_slice(payload);
        self.keep(
            missed,
            RedoFrame {
                kind,
                hash,
                loc,
                payload: copy,
                checked,
            },
        )
    }

    fn keep(&mut self, missed: Hash, f: RedoFrame) -> Result<(), StoreError> {
        let id = self.next;
        self.next += 1;
        self.waits.try_reserve(1).map_err(|_| grow())?;
        let w = self.waits.entry(missed).or_default();
        w.try_reserve(1).map_err(|_| grow())?;
        w.push(id);
        self.kept.insert(id, f);
        Ok(())
    }

    /// After the frame of logical kind `kind` and hash `hash` is noted in `r`: each kept frame
    /// that waits for it, in log order, is derived again by `derive`; its rows go on `out`, or
    /// it waits again for the next object it misses.
    pub(crate) fn on_noted(
        &mut self,
        r: &Resolver<'_>,
        kind: u8,
        hash: &Hash,
        out: &mut Vec<IndexEntry>,
        derive: Derive<'_>,
    ) -> Result<(), StoreError> {
        if !matches!(kind, kinds::BLOCK | kinds::LANDING) {
            return Ok(());
        }
        let Some(ids) = self.waits.remove(hash) else {
            return Ok(());
        };
        for id in ids {
            let Some(f) = self.kept.remove(&id) else {
                continue;
            };
            let es = derive(r, f.redone())?;
            match r.take_missed() {
                Some(next) => self.keep(next, f)?,
                None => {
                    out.try_reserve(es.len()).map_err(|_| grow())?;
                    out.extend(es);
                }
            }
        }
        Ok(())
    }

    /// At the batch's end: each frame still kept, in log order, gives the rows `derive` reads
    /// now; then none is kept.
    pub(crate) fn finish(
        &mut self,
        r: &Resolver<'_>,
        out: &mut Vec<IndexEntry>,
        derive: Derive<'_>,
    ) -> Result<(), StoreError> {
        self.waits.clear();
        for (_, f) in std::mem::take(&mut self.kept) {
            let es = derive(r, f.redone())?;
            r.take_missed();
            out.try_reserve(es.len()).map_err(|_| grow())?;
            out.extend(es);
        }
        Ok(())
    }
}

/// The cause id of a KeepSuspect item, `reaffirm:<id>@<12 lowercase hex digits>`.
pub(crate) fn reaffirm_cause(item: &str) -> Option<BlockId> {
    let (id, v) = item.strip_prefix("reaffirm:")?.split_once('@')?;
    let hex = v.len() == 12 && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    BlockId::from_string(id.to_string()).filter(|_| hex)
}

/// The plan table entries of the frame of `kind` with hash `hash` at `loc`: a PLAN's
/// ([`plan_entries`]), a KeepSuspect ANSWER's ([`answer_entries`]) and a TRANSITION's
/// ([`transition_entries`]); none for any other kind. The one derivation that live writes,
/// replays, fsck and the captured folds share. A PLAN that does not decode is `Decode`; an
/// ANSWER or TRANSITION that does not decode gives none (its own checks report it).
pub(crate) fn entries(
    kind: u8,
    hash: Hash,
    loc: Location,
    payload: &[u8],
    r: &Resolver<'_>,
) -> Result<Vec<IndexEntry>, StoreError> {
    match kind {
        kinds::PLAN => plan_entries(hash, loc, 0, payload, r),
        kinds::ANSWER => answer_entries(hash, loc, payload, r),
        kinds::TRANSITION => Ok(
            match crate::codec::decode_record::<TransitionsV1>(kinds::TRANSITION, payload) {
                Ok(t) => transition_entries(&t, loc),
                Err(_) => vec![],
            },
        ),
        // a marked frame (a record in an optional encoding): its logical kind and its body
        raw if crate::codec::logical_kind(raw) != raw => match crate::codec::split(raw, payload) {
            Ok(o) if o.kind == kinds::PLAN => plan_entries(hash, loc, o.version, o.body, r),
            Ok(o) if o.kind == kinds::TRANSITION => {
                Ok(match crate::codec::decode_split::<TransitionsV1>(&o) {
                    Ok(t) => transition_entries(&t, loc),
                    Err(_) => vec![],
                })
            }
            _ => Ok(vec![]),
        },
        _ => Ok(vec![]),
    }
}

/// A PLAN's entries, from its frame of encoding `version` and body `body` alone (a whole
/// version or a delta: both hold the metadata whole, so no predecessor is read): an unsealed
/// version's bound proposal; a seal's landing, each of its decisions at the landing's position,
/// and each deferred non-code item it seals with an accepting ANSWER. A record that decodes and
/// breaks a rule still gives them (fsck reports it).
pub(crate) fn plan_entries(
    hash: Hash,
    loc: Location,
    version: u16,
    body: &[u8],
    r: &Resolver<'_>,
) -> Result<Vec<IndexEntry>, StoreError> {
    let (p, _) = plan_record::decode_body(version, body)
        .map_err(|_| StoreError::Decode(damage(&hash, INVALID_FIELDS)))?;
    let mut out = vec![];
    let Some(seal) = p.seal() else {
        if let Some(proposal) = p.proposal() {
            out.push(IndexEntry::PlanProposal {
                proposal,
                plan: hash,
                at: loc,
            });
        }
        return Ok(out);
    };
    out.push(IndexEntry::PlanSeal {
        landing: seal.landing,
        seal: hash,
        at: loc,
    });
    if let Some(landing_at) = r.landing_at(&seal.landing)? {
        out.extend(seal.decisions.iter().map(|d| IndexEntry::PlanDecision {
            decision: d.clone(),
            landing_at,
            seal: hash,
            at: loc,
        }));
    }
    for i in &seal.items {
        let (Some(answer), PlanOutcome::Deferred) = (i.answer, i.outcome) else {
            continue;
        };
        if i.kind == PlanKind::UpdateImplementation {
            continue;
        }
        if let Some(block) = BlockId::from_string(i.subject.clone()) {
            out.push(IndexEntry::DeferralAccept {
                block,
                cause: i.cause.clone(),
                source: AcceptedDeferral::Plan {
                    seal: hash,
                    item: i.id,
                    answer,
                    at: loc,
                },
            });
        }
    }
    Ok(out)
}

/// A KeepSuspect ANSWER's entries: one acceptance per member block its targets (BLOCK
/// versions) name, for the cause its item `reaffirm:<id>@<version12>` names. An answer that
/// breaks a rule gives none.
pub(crate) fn answer_entries(
    hash: Hash,
    loc: Location,
    payload: &[u8],
    r: &Resolver<'_>,
) -> Result<Vec<IndexEntry>, StoreError> {
    let Ok(a) = crate::codec::decode_record::<Answer>(kinds::ANSWER, payload) else {
        return Ok(vec![]);
    };
    if a.act != AnswerAct::KeepSuspect || crate::answer::invalid(&a).is_some() {
        return Ok(vec![]);
    }
    let Some(cause) = reaffirm_cause(&a.item) else {
        return Ok(vec![]);
    };
    let mut blocks = BTreeSet::new();
    for t in &a.targets {
        if let Some(id) = r.block_id(t)? {
            blocks.insert(id);
        }
    }
    Ok(blocks
        .into_iter()
        .map(|block| IndexEntry::DeferralAccept {
            block,
            cause: cause.clone(),
            source: AcceptedDeferral::KeepSuspect {
                answer: hash,
                at: loc,
            },
        })
        .collect())
}

/// A TRANSITION's entries: a clear of each (block, target) pair its suspect moves make gone and
/// do not make new again. A reason-only replacement (gone and new on one pair) clears nothing.
/// Only a local target names a deferral pair: a move on a cited target clears none.
pub(crate) fn transition_entries(t: &TransitionsV1, loc: Location) -> Vec<IndexEntry> {
    fn local(m: &SuspectMoveV1) -> Option<(&BlockId, &BlockId)> {
        match &m.target {
            SuspectTarget::Local(target) => Some((&m.block, target)),
            SuspectTarget::Foreign(_) => None,
        }
    }
    let new: BTreeSet<(&BlockId, &BlockId)> = t.new.iter().filter_map(local).collect();
    let gone: BTreeSet<(&BlockId, &BlockId)> = t
        .gone
        .iter()
        .filter_map(local)
        .filter(|p| !new.contains(p))
        .collect();
    gone.into_iter()
        .map(|(b, c)| IndexEntry::DeferralClear {
            block: b.clone(),
            cause: c.clone(),
            at: loc,
        })
        .collect()
}

// -------------------------------------------------------------------------------------------
// the writers

/// The writers' view of a batch being prepared: the store as it stands, the frames of its open
/// held batch, and the frames `items` that come before the plan in its own write.
struct WriteLookup<'a> {
    store: &'a Store,
    items: &'a [(u8, Vec<u8>)],
}

impl WriteLookup<'_> {
    /// The payload of `kind` and `h` among `items`.
    /// The body of the item of logical kind `kind` with hash `h`, as `crate::codec` splits it.
    fn item(&self, kind: u8, h: &Hash) -> Option<(u16, &[u8])> {
        self.items
            .iter()
            .find(|(k, p)| crate::codec::logical_kind(*k) == kind && Hash::of(p) == *h)
            .and_then(|(k, p)| crate::codec::split(*k, p).ok().map(|o| (o.version, o.body)))
    }

    /// The plans among `items`, in order, by their frames' metadata.
    fn item_plans(&self) -> impl Iterator<Item = (Hash, PlanRecord)> + '_ {
        self.items
            .iter()
            .filter(|(k, _)| crate::codec::logical_kind(*k) == kinds::PLAN)
            .filter_map(|(k, p)| {
                plan_record::decode(*k, p)
                    .ok()
                    .map(|(plan, _)| (Hash::of(p), plan))
            })
    }
}

impl PlanLookup for WriteLookup<'_> {
    fn place(&self, kind: u8, h: &Hash) -> Result<Place, StoreError> {
        if self.item(kind, h).is_some() {
            return Ok(Place::Batch);
        }
        let open = self.store.open_batch().unwrap_or(&[]);
        if open
            .iter()
            .any(|(k, f)| crate::codec::logical_kind(*k) == kind && f == h)
        {
            return Ok(Place::Batch);
        }
        Ok(if self.store.has_kind(kind, h)? {
            Place::Log
        } else {
            Place::Missing
        })
    }

    fn read(&self, kind: u8, h: &Hash) -> Result<(u16, Vec<u8>), StoreError> {
        match self.item(kind, h) {
            Some((v, p)) => Ok((v, p.to_vec())),
            None => self.store.get_versioned_body(kind, h),
        }
    }

    fn latest(&self, view: &str) -> Result<Option<Hash>, StoreError> {
        if let Some((h, _)) = self.item_plans().filter(|(_, p)| p.view() == view).last() {
            return Ok(Some(h));
        }
        self.store
            .get_ref(&plan_ref(view))?
            .map(|v| crate::index::hash_from(&v, "plan ref"))
            .transpose()
    }

    fn bound(&self, p: &Hash) -> Result<Option<Hash>, StoreError> {
        let mut plans = self.item_plans();
        if let Some((h, _)) = plans.find(|(_, q)| q.seal().is_none() && q.proposal() == Some(*p)) {
            return Ok(Some(h));
        }
        Ok(self.store.index().plan_proposal(p)?.map(|(h, _)| h))
    }

    fn sealed(&self, l: &Hash) -> Result<Option<Hash>, StoreError> {
        let mut plans = self.item_plans();
        if let Some((h, _)) = plans.find(|(_, q)| q.seal().is_some_and(|s| s.landing == *l)) {
            return Ok(Some(h));
        }
        Ok(self.store.index().plan_seal(l)?.map(|(h, _)| h))
    }

    fn landed(&self, p: &Hash) -> Result<bool, StoreError> {
        let Some(version) = typed::<Proposal>(self, kinds::PROPOSAL, p)? else {
            return Ok(false);
        };
        for c in &version.changes {
            // as the log stands: a carrier that left canon still landed the version
            if self.store.index().first_carrier(c, None)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn landing_here(&self, p: &Hash) -> Result<Option<Hash>, StoreError> {
        Ok(self
            .items
            .iter()
            .filter(|(k, _)| crate::codec::logical_kind(*k) == kinds::LANDING)
            .find(|(k, b)| {
                crate::codec::decode_bounded::<LandingRecord>(*k, b).is_ok_and(|l| l.proposal == *p)
            })
            .map(|(_, b)| Hash::of(b)))
    }

    fn holder(&self) -> bool {
        matches!(self.store.mode(), Ok(StoreMode::Holder))
    }
}

/// The draft id of a plan version that names it in a writer's early refusals: the hash of its
/// whole version-2 frame (`Plan::id`). A stored version and every reference to it use its
/// prepared frame's hash instead ([`Store::prepare_plan`]).
pub(crate) fn plan_hash(plan: &Plan) -> Hash {
    plan.id()
}

/// A plan version prepared for a write: `value` carries the selected frame's identity, and
/// `frame` is that frame. Its id (`value.id()`, `frame.hash()`) is the one a ref and a seal name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedPlan {
    pub value: Plan,
    pub frame: crate::codec::EncodedObject,
}

/// The frame of `plan` as the plan writer stores it after what `look` reads (D-3PNRK): a whole
/// version-2 frame for a chain's first version, after [`MAX_PLAN_DELTA_DEPTH`] consecutive
/// deltas, or when the delta frame would be at least as large; else the delta from its
/// predecessor. A predecessor that cannot be read or hydrated gives a whole frame, which the
/// plan check then refuses.
fn select_frame(
    plan: &Plan,
    look: &dyn PlanLookup,
) -> Result<crate::codec::EncodedObject, StoreError> {
    // every new version takes encoding 2, whole or delta; its predecessor may be of any
    // readable encoding, and keeps its own identity
    use rdy_model::encoding::PLAN_NEIGHBOR_ENCODING;
    use rdy_model::plan_encoding::{PlanDeltaV1, delta_body, full_body};
    let framed = |body: Vec<u8>| crate::codec::EncodedObject {
        kind: kinds::PLAN,
        version: PLAN_NEIGHBOR_ENCODING,
        payload: [&PLAN_NEIGHBOR_ENCODING.to_le_bytes()[..], &body].concat(),
    };
    let full = framed(full_body(plan));
    let (Some(stable), Some(prev)) = (plan.stable, plan.prev) else {
        return Ok(full);
    };
    let read = frames_of(look);
    match plan_record::delta_depth(&prev, &read)? {
        Some(depth) if depth < rdy_model::plan_encoding::MAX_PLAN_DELTA_DEPTH => {}
        _ => return Ok(full),
    }
    let Some(q) = hydrate(look, &prev)? else {
        return Ok(full);
    };
    let delta = framed(delta_body(&PlanDeltaV1::between(
        stable, prev, &q.answers, plan,
    )));
    Ok(if delta.payload.len() < full.payload.len() {
        delta
    } else {
        full
    })
}

impl Store {
    /// Writes the answer-only plan version `plan` and moves `plan/<view>` to it, in one batch
    /// (D-4JMPH). Returns its id, its prepared frame's hash. A version that binds a proposal or
    /// carries a seal is refused: only the proposal and landing composition writes those,
    /// beside their own records. A version that breaks a rule is refused (`plan <hash>:
    /// <reason>`), with nothing written.
    pub fn put_plan(&mut self, plan: &Plan) -> Result<Hash, StoreError> {
        self.ensure_writable()?;
        let id = plan_hash(plan);
        if plan.seal.is_some() {
            return Err(refused(&id, INVALID_SEAL));
        }
        if plan.proposal.is_some() {
            return Err(refused(&id, INVALID_PROPOSAL));
        }
        let (id, items) = self.plan_frames(plan, &[])?;
        self.write_guarded(items)?;
        Ok(id)
    }

    /// The frames that write `plan` after `batch` (the earlier frames of its own write): the
    /// PLAN frame [`Store::prepare_plan`] selects, then `plan/<view>` naming its hash. Nothing
    /// is written. The proposal and landing composition put these frames in their own batch.
    pub(crate) fn plan_frames(
        &self,
        plan: &Plan,
        batch: &[(u8, Vec<u8>)],
    ) -> Result<(Hash, Frames), StoreError> {
        let prepared = self.prepare_plan(plan, batch)?;
        let id = prepared.frame.hash();
        let mut items = vec![prepared.frame.into_item()];
        items.extend(self.ref_items_pub(vec![(plan_ref(&plan.view), id.0.to_vec())]));
        Ok((id, items))
    }

    /// The frame the plan writer would store `plan` in after `batch`, unchecked: a whole
    /// version or the delta from its predecessor (see [`Store::prepare_plan`]). A test names a
    /// refused version's hash by it.
    #[doc(hidden)]
    pub fn select_plan_frame(
        &self,
        plan: &Plan,
        batch: &[(u8, Vec<u8>)],
    ) -> Result<crate::codec::EncodedObject, StoreError> {
        let look = WriteLookup {
            store: self,
            items: batch,
        };
        select_frame(plan, &look)
    }

    /// How many consecutive deltas the stored plan version `h` ends, as the writer's frame
    /// choice counts them (metadata only): a test's view of the 128-delta rule.
    #[doc(hidden)]
    pub fn plan_delta_depth_for_tests(&self, h: &Hash) -> Result<Option<usize>, StoreError> {
        plan_record::delta_depth(h, &self.reader().plan_frames_read())
    }

    /// Prepares `plan` as the frame after `batch` (D-3PNRK): selects its frame (a whole version
    /// or a delta, whichever the writer's rule chooses; a caller's `read_identity` is ignored)
    /// and checks it: the frame within the record bounds, the version's own rules and its
    /// chain, bound proposal and seal against the store and the batch. The prepared value
    /// carries the frame's identity, the id every ref and seal names. A broken rule is
    /// `Refused` with `plan <hash>: <reason>`, the hash the selected frame's. Writes nothing.
    pub fn prepare_plan(
        &self,
        plan: &Plan,
        batch: &[(u8, Vec<u8>)],
    ) -> Result<PreparedPlan, StoreError> {
        let look = WriteLookup {
            store: self,
            items: batch,
        };
        let frame = select_frame(plan, &look)?;
        let id = frame.hash();
        // the whole version within the bounds, whatever form stores it: a delta's version
        // reconstructs to it
        let whole = rdy_model::plan_encoding::full_body(plan);
        let body = &frame.payload[2..];
        if whole.len() > MAX_PLAN_BYTES
            || plan_record::decode_body(frame.version, body).is_err()
            || bounded::decode::<rdy_model::plan_encoding::PlanRecordV1>(&whole).is_err()
        {
            return Err(refused(&id, INVALID_FIELDS));
        }
        if let Some(reason) = invalid_record_in(plan, frame.version) {
            return Err(refused(&id, reason));
        }
        if let Some(reason) = invalid_context(&id, plan, &look)? {
            return Err(refused(&id, reason));
        }
        let mut value = plan.clone();
        value.read_identity = Some(frame.identity());
        Ok(PreparedPlan { value, frame })
    }
}

// -------------------------------------------------------------------------------------------
// the reads

impl StoreReader {
    /// The PLAN frames this reader holds, as the plan fold reads them.
    pub(crate) fn plan_frames_read(&self) -> impl Fn(&Hash) -> PlanFrame + '_ {
        move |h| match self.get_versioned_body(kinds::PLAN, h) {
            Ok(v) => Ok(Some(v)),
            Err(StoreError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The plan version `h`, hydrated within its bounds through the one plan fold
    /// (`crate::plan_record::fold`): a whole version, or the whole version it follows with each
    /// delta after it applied. It keeps `h`'s stored identity. A record that does not decode is
    /// `plan <h>: invalid fields`, a broken chain `plan <h'>: invalid chain`.
    pub fn plan(&self, h: &Hash) -> Result<Plan, StoreError> {
        match self.get_versioned_body(kinds::PLAN, h) {
            Err(StoreError::NotFound(_)) if self.has(h)? => {
                let (k, _) = self.get_raw(h)?;
                return Err(StoreError::Decode(format!(
                    "{h} is not a plan (object kind {k})"
                )));
            }
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        plan_record::fold(h, &self.plan_frames_read()).map_err(FoldError::into_store)
    }

    /// The proposal version that the chain with the latest version `plan` last bound: the
    /// `proposal` of the newest version from `plan` back through `prev` that names one, or
    /// `None` when none does (O6). It reads the metadata of each answer-only version after the
    /// last bound one, each frame once, and hydrates none.
    pub fn last_bound_proposal(&self, plan: &Plan) -> Result<Option<Hash>, StoreError> {
        last_bound(plan.proposal, plan.prev, &self.plan_frames_read())
    }

    /// The unsealed version bound to proposal version `proposal` whose frame lies before `end`
    /// (a captured log end). A seal never binds: an unbound proposal has none.
    pub fn plan_of_proposal(
        &self,
        proposal: &Hash,
        end: Location,
    ) -> Result<Option<Hash>, StoreError> {
        Ok(self
            .index()
            .plan_proposal(proposal)?
            .filter(|(_, at)| *at < end)
            .map(|(h, _)| h))
    }

    /// The seal of landing `landing` whose frame lies before `end`.
    pub fn plan_of_landing(
        &self,
        landing: &Hash,
        end: Location,
    ) -> Result<Option<Hash>, StoreError> {
        Ok(self
            .index()
            .plan_seal(landing)?
            .filter(|(_, at)| *at < end)
            .map(|(h, _)| h))
    }

    /// The seals that name decision `decision`, in their landings' log order, each before `end`.
    pub fn plans_of_decision(
        &self,
        decision: &BlockId,
        end: Location,
    ) -> Result<Vec<Hash>, StoreError> {
        Ok(self
            .index()
            .plan_decision_rows(decision)?
            .into_iter()
            .filter(|(_, at)| *at < end)
            .map(|(h, _)| h)
            .collect())
    }

    /// The latest acceptance of deferring `block`'s work owed to `cause`, as the log stood at
    /// `end`: none when no acceptance lies before `end`, or a TRANSITION before `end` cleared
    /// the pair after its latest acceptance there.
    pub fn accepted_deferral(
        &self,
        block: &BlockId,
        cause: &BlockId,
        end: Location,
    ) -> Result<Option<AcceptedDeferral>, StoreError> {
        let pair = [(block.clone(), cause.clone())];
        Ok(self.accepted_deferrals(&pair, end)?.pop().flatten())
    }

    /// [`StoreReader::accepted_deferral`] of each of `pairs` (block, cause), in order: at most
    /// [`MAX_DEFERRAL_PAIRS`]. A pair whose latest acceptance lies before `end` reads its table
    /// row; the pairs whose row is newer are folded over the log before `end`, batch by batch,
    /// with the table's own reducer and one optional value per pair.
    pub fn accepted_deferrals(
        &self,
        pairs: &[(BlockId, BlockId)],
        end: Location,
    ) -> Result<Vec<Option<AcceptedDeferral>>, StoreError> {
        if pairs.len() > MAX_DEFERRAL_PAIRS {
            return Err(StoreError::Refused(format!(
                "a deferral read takes at most {MAX_DEFERRAL_PAIRS} pairs"
            )));
        }
        let mut out = Vec::new();
        out.try_reserve_exact(pairs.len())
            .map_err(|_| StoreError::Refused("the deferral read could not grow".into()))?;
        let mut fold: BTreeMap<(BlockId, BlockId), Option<DeferralRow>> = BTreeMap::new();
        for (block, cause) in pairs {
            match self.index().deferral_row(block, cause)? {
                None => out.push(None),
                Some(r) if r.source.at() < end => {
                    out.push(r.cleared.is_none_or(|c| c >= end).then_some(r.source));
                }
                // the latest acceptance is past `end`: the pair is folded over the prefix
                Some(_) => {
                    fold.insert((block.clone(), cause.clone()), None);
                    out.push(None);
                }
            }
        }
        if fold.is_empty() {
            return Ok(out);
        }
        self.fold_deferrals(end, &mut fold)?;
        for (slot, pair) in out.iter_mut().zip(pairs) {
            if let Some(row) = fold.get(pair) {
                *slot = row.filter(|r| r.cleared.is_none()).map(|r| r.source);
            }
        }
        Ok(out)
    }

    /// Folds the deferral entries of the sealed batches before `end` into `rows`, for its pairs
    /// only: each batch's frames once, with a resolver of that batch's frames, and no batch kept.
    fn fold_deferrals(
        &self,
        end: Location,
        rows: &mut BTreeMap<(BlockId, BlockId), Option<DeferralRow>>,
    ) -> Result<(), StoreError> {
        let held = HeldBefore::new(self);
        let mut r = Resolver::new(&held);
        let mut redo = BatchRedo::default();
        let derive: Derive<'_> = &|r, f| entries(f.kind, f.hash, f.loc, f.payload, r);
        self.for_each_batch(end, |b| {
            r.clear();
            held.start.set(b.start);
            // the batch's entries in log order, as the index derives them, then folded
            let mut es: Vec<IndexEntry> = vec![];
            let mut at = b.start;
            for f in &b.frames {
                let loc = at;
                let (kind, hash, len) = match f {
                    crate::dump::Frame::Present {
                        kind,
                        hash,
                        payload,
                    } => {
                        let e = entries(*kind, *hash, loc, payload, &r)?;
                        redo.take(&r, e, &mut es, *kind, *hash, loc, payload, None)?;
                        r.note(crate::codec::logical_kind(*kind), *hash, loc)?;
                        (*kind, *hash, payload.len() as u64)
                    }
                    crate::dump::Frame::Dropped {
                        kind, hash, len, ..
                    } => {
                        r.note(crate::codec::logical_kind(*kind), *hash, loc)?;
                        (*kind, *hash, u64::from(*len))
                    }
                };
                redo.on_noted(&r, crate::codec::logical_kind(kind), &hash, &mut es, derive)?;
                at.offset += FRAME_HEADER + len;
            }
            redo.finish(&r, &mut es, derive)?;
            for e in &es {
                if let Some((b, c)) = pair_of(e)
                    && let Some(row) = rows.get_mut(&(b.clone(), c.clone()))
                {
                    *row = reduce(*row, e);
                }
            }
            Ok(())
        })
    }
}

/// [`entries`] for fsck's walk: an ANSWER or TRANSITION that does not decode gives none (its
/// own checks report it); a PLAN's error stands.
fn checked_entries(
    kind: u8,
    hash: Hash,
    loc: Location,
    payload: &[u8],
    r: &Resolver<'_>,
) -> Result<Vec<IndexEntry>, StoreError> {
    match entries(kind, hash, loc, payload, r) {
        Err(_) if crate::codec::logical_kind(kind) != kinds::PLAN => Ok(vec![]),
        x => x,
    }
}

// -------------------------------------------------------------------------------------------
// fsck

/// The most proposals one checked batch's landing lookup maps ([`BatchLandings`]).
pub const MAX_BATCH_LANDING_PROPOSALS: usize = 1_000_000;

thread_local! {
    /// A test's smaller cap of [`BatchLandings`], on this thread.
    static BATCH_LANDING_CAP: Cell<Option<usize>> = const { Cell::new(None) };
    /// How many LANDING records this thread's plan checks decoded to find a plan's landing.
    static LANDING_DECODES: Cell<u64> = const { Cell::new(0) };
}

/// Test hook: until the guard drops, the batch landing lookup of this thread's plan checks maps
/// at most `cap` proposals. No environment, CLI or MCP path reaches it.
#[doc(hidden)]
pub fn batch_landing_cap_for_tests(cap: usize) -> BatchLandingCap {
    BATCH_LANDING_CAP.with(|c| c.set(Some(cap)));
    BatchLandingCap(())
}

/// The guard of [`batch_landing_cap_for_tests`].
#[doc(hidden)]
#[must_use]
pub struct BatchLandingCap(());

impl Drop for BatchLandingCap {
    fn drop(&mut self) {
        BATCH_LANDING_CAP.with(|c| c.set(None));
    }
}

/// How many LANDING records this thread's plan checks decoded to find a plan's landing since the
/// last call, which resets the count: a test's counting reader.
#[doc(hidden)]
pub fn take_landing_decodes_for_tests() -> u64 {
    LANDING_DECODES.with(|c| c.replace(0))
}

/// The proposal-to-landing map of one checked batch (revision 2): each proposal version maps to
/// the first landing of the batch, in log order, that lands it. It is filled lazily from the
/// batch's landings already met, in log order, so each landing is decoded once per batch and a
/// later landing never answers for an earlier plan; a malformed landing maps nothing, as the
/// scan skips it, and a read error stops the check where the scan would. At most
/// [`MAX_BATCH_LANDING_PROPOSALS`] proposals are mapped; past that cap a proposal absent from
/// the map is found by the scan, as before. It lives for one check call and is cleared at each
/// batch's commit marker.
#[derive(Default)]
struct BatchLandings {
    /// proposal version -> its first landing in the batch
    first: HashMap<Hash, Hash>,
    /// How many of the batch's landings were decoded into `first`.
    decoded: usize,
    /// Whether the cap stopped an insertion: a missing proposal may then be past it.
    capped: bool,
}

impl BatchLandings {
    fn clear(&mut self) {
        self.first.clear();
        self.decoded = 0;
        self.capped = false;
    }
}

/// What the walk of `check_plans` folds from the plans it checked: each view's latest plan, the
/// first plan of each seal's landing and of each bound proposal, and the open batch's landings.
#[derive(Default)]
struct PlanFold {
    latest: HashMap<String, Hash>,
    bound: HashMap<Hash, Hash>,
    sealed: HashMap<Hash, Hash>,
    landings: RefCell<BatchLandings>,
}

impl PlanFold {
    /// fsck's view of the log at a plan of the batch at `batch_start` whose frames `batch` it
    /// reads, by the holder's rules or a project's (`holder`).
    fn look<'a>(
        &'a self,
        reader: &'a StoreReader,
        holder: bool,
        batch_start: Location,
        batch: &'a [(u8, Hash)],
    ) -> CheckLookup<'a> {
        CheckLookup {
            reader,
            holder,
            batch_start,
            batch,
            latest: &self.latest,
            bound: &self.bound,
            sealed: &self.sealed,
            landings: &self.landings,
        }
    }

    /// Folds in the checked plan `p` (hash `hash`): its view's latest plan (not for a fetched
    /// plan, which names no local view's chain: no `plan/` ref names it), and its seal's
    /// landing or its bound proposal.
    fn fold(&mut self, p: &Plan, hash: Hash, from_fetch: bool) {
        if !from_fetch {
            self.latest.insert(p.view.clone(), hash);
        }
        match &p.seal {
            Some(s) => {
                self.sealed.entry(s.landing).or_insert(hash);
            }
            None => {
                if let Some(prop) = p.proposal {
                    self.bound.entry(prop).or_insert(hash);
                }
            }
        }
    }
}

/// fsck's view of the log at one plan's frame: the frames of the plan's batch (before it in a
/// project; the whole batch by the holder's rules, which keep no order inside a batch), and
/// what the walk folded from the plans checked before it.
struct CheckLookup<'a> {
    reader: &'a StoreReader,
    holder: bool,
    batch_start: Location,
    batch: &'a [(u8, Hash)],
    latest: &'a HashMap<String, Hash>,
    bound: &'a HashMap<Hash, Hash>,
    sealed: &'a HashMap<Hash, Hash>,
    landings: &'a RefCell<BatchLandings>,
}

impl CheckLookup<'_> {
    /// The landing `l` read for a plan's landing lookup: its record, None when it does not
    /// decode (the scan skips it). Counted for tests.
    fn landing(&self, l: &Hash) -> Result<Option<LandingRecord>, StoreError> {
        LANDING_DECODES.with(|c| c.set(c.get() + 1));
        typed::<LandingRecord>(self, kinds::LANDING, l)
    }

    /// The first landing of the plan's batch, before it, that lands proposal version `p`: from
    /// the batch's map, which decodes the landings not yet met in log order; past the map's cap,
    /// the scan of every earlier landing of the batch.
    fn batch_landing(&self, p: &Hash) -> Result<Option<Hash>, StoreError> {
        let cap = BATCH_LANDING_CAP
            .with(Cell::get)
            .unwrap_or(MAX_BATCH_LANDING_PROPOSALS);
        let mut map = self.landings.borrow_mut();
        if let Some(l) = map.first.get(p) {
            return Ok(Some(*l));
        }
        let batch_landings = self
            .batch
            .iter()
            .filter(|(k, _)| crate::codec::logical_kind(*k) == kinds::LANDING)
            .map(|(_, l)| *l);
        for l in batch_landings.skip(map.decoded) {
            let landed = self.landing(&l)?;
            map.decoded += 1;
            let Some(landed) = landed else {
                continue;
            };
            if !map.first.contains_key(&landed.proposal) {
                if map.first.len() >= cap {
                    map.capped = true;
                } else {
                    map.first
                        .try_reserve(1)
                        .map_err(|_| StoreError::Refused("the plan check could not grow".into()))?;
                    map.first.insert(landed.proposal, l);
                }
            }
            if landed.proposal == *p {
                return Ok(Some(map.first.get(p).copied().unwrap_or(l)));
            }
        }
        if !map.capped {
            return Ok(None);
        }
        drop(map);
        // past the cap: the scan, in log order, as before the map
        for (_, l) in self
            .batch
            .iter()
            .filter(|(k, _)| crate::codec::logical_kind(*k) == kinds::LANDING)
        {
            if self.landing(l)?.is_some_and(|x| x.proposal == *p) {
                return Ok(Some(*l));
            }
        }
        Ok(None)
    }
}

impl PlanLookup for CheckLookup<'_> {
    fn place(&self, kind: u8, h: &Hash) -> Result<Place, StoreError> {
        if self.batch.iter().any(|(k, f)| *k == kind && f == h) {
            return Ok(Place::Batch);
        }
        Ok(match self.reader.index().typed(kind, h)? {
            Some(at) if at < self.batch_start => Place::Log,
            _ => Place::Missing,
        })
    }

    fn read(&self, kind: u8, h: &Hash) -> Result<(u16, Vec<u8>), StoreError> {
        self.reader.get_versioned_body(kind, h)
    }

    fn latest(&self, view: &str) -> Result<Option<Hash>, StoreError> {
        Ok(self.latest.get(view).copied())
    }

    fn bound(&self, p: &Hash) -> Result<Option<Hash>, StoreError> {
        Ok(self.bound.get(p).copied())
    }

    fn sealed(&self, l: &Hash) -> Result<Option<Hash>, StoreError> {
        Ok(self.sealed.get(l).copied())
    }

    fn landed(&self, p: &Hash) -> Result<bool, StoreError> {
        let Some(version) = typed::<Proposal>(self, kinds::PROPOSAL, p)? else {
            return Ok(false);
        };
        for c in &version.changes {
            // as the log stood before the batch: a carrier that left canon since still landed it
            if self
                .reader
                .index()
                .first_carrier(c, Some(self.batch_start))?
                .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn landing_here(&self, p: &Hash) -> Result<Option<Hash>, StoreError> {
        let lands = |l: &Hash| -> Result<bool, StoreError> {
            Ok(typed::<LandingRecord>(self, kinds::LANDING, l)?.is_some_and(|x| x.proposal == *p))
        };
        if let Some(l) = self.batch_landing(p)? {
            return Ok(Some(l));
        }
        if !self.holder {
            return Ok(None);
        }
        let Some(version) = typed::<Proposal>(self, kinds::PROPOSAL, p)? else {
            return Ok(None);
        };
        for c in &version.changes {
            if let Some(l) = self.reader.index().first_carrier(c, None)?
                && self.place(kinds::LANDING, &l)? == Place::Log
                && lands(&l)?
            {
                return Ok(Some(l));
            }
        }
        Ok(None)
    }

    fn holder(&self) -> bool {
        self.holder
    }

    fn held_anywhere(&self, kind: u8, h: &Hash) -> Result<bool, StoreError> {
        Ok(self.reader.index().typed(kind, h)?.is_some())
    }
}

impl StoreReader {
    /// The fsck rules of the change plans (closed; see the module docs), in log order up to what
    /// the index holds: every PLAN decodes, keeps its own rules and its chain, bound proposal
    /// and seal; in a project, every view's latest plan is its `plan/<view>` ref and every
    /// `plan/` ref names its view's latest plan; the four plan tables hold exactly the rows the
    /// log gives; and so do the assessment table and the first briefed change
    /// (`check_readiness_rows`) and the two dispute tables (`check_dispute_rows`), in the same
    /// walk. Returns how many PLAN records the log holds.
    pub(crate) fn check_plans(&self) -> Result<usize, StoreError> {
        let holder = matches!(self.mode(), Ok(StoreMode::Holder));
        let upto = self.index().indexed_upto()?;
        let origin = Location {
            segment: 0,
            offset: 0,
        };
        let mut n = 0usize;
        let mut batch: Vec<(u8, Hash)> = vec![];
        let mut batch_start = origin;
        let mut fold = PlanFold::default();
        // the carried chains of the history refs (D-4PV25): an incomplete ref's frontier links
        // may be absent; a complete ref's, or any in a full check, must be held, perhaps in a
        // later batch of the history
        let carried = self.carried_plan_chain()?;
        // the derived rows the log gives, from the same entries and reducer as the index
        let want = crate::index::Index::in_memory()?;
        let mut rows: Vec<IndexEntry> = vec![];
        // a batch's rows read the index only before the batch, as its append did
        let held = HeldBefore::new(self);
        let mut r = Resolver::new(&held);
        let derive: Derive<'_> = &|r, f| checked_entries(f.kind, f.hash, f.loc, f.payload, r);
        // the batches a fetch or a fork's take wrote (`redaction_io::marks_fetched`): their plans
        // came from another store, so they keep the holder's rules and move no plan ref
        let fetched = if holder {
            BTreeSet::new()
        } else {
            self.fetched_batches(origin, upto)?
        };
        // the plans of the open batch that keep the holder's rules, in log order: each is
        // checked against the whole batch once the batch ends
        let mut pending: Vec<Hash> = vec![];
        let mut redo = BatchRedo::default();
        self.for_each_record_from(origin, upto, |at, frame, next| {
            let (kind, hash, payload, residue) = match frame {
                StoredFrame::Present {
                    kind,
                    hash,
                    payload,
                } => (kind, hash, Some(payload), None),
                StoredFrame::Dropped {
                    kind,
                    hash,
                    residue,
                    ..
                } => (kind, hash, None, residue),
            };
            // the frame's logical kind; a record's rules read its body
            let raw = kind;
            let kind = crate::codec::logical_kind(raw);
            rows.extend(self.readiness_entries(raw, hash, at, payload, residue)?);
            if kind == kinds::BATCH_COMMIT {
                // the batch's rows as the index derives them
                redo.finish(&r, &mut rows, derive)?;
                let from_fetch = fetched.contains(&batch_start);
                self.check_batch_plans(
                    &mut pending,
                    batch_start,
                    &batch,
                    from_fetch,
                    &mut fold,
                    &carried,
                )?;
                batch.clear();
                batch_start = next;
                r.clear();
                fold.landings.borrow_mut().clear();
                return Ok(());
            }
            if batch.is_empty() {
                batch_start = at;
                held.start.set(at);
            }
            // a frame whose encoding does not split is the frame checks' to report; a PLAN's is
            // its damage
            let stored = payload;
            let payload = match payload.map(|p| crate::codec::split(raw, p)) {
                Some(Ok(o)) => Some(o.body),
                Some(Err(_)) if kind == kinds::PLAN => {
                    return Err(StoreError::Decode(damage(&hash, INVALID_FIELDS)));
                }
                Some(Err(_)) | None => None,
            };
            if let Some(payload) = payload {
                if matches!(kind, kinds::PLAN | kinds::ANSWER | kinds::TRANSITION) {
                    // a TRANSITION and a PLAN by their stored frames, so their encodings are read
                    // (repo links, plan deltas)
                    let (k, p) = match (kind, stored) {
                        (kinds::TRANSITION | kinds::PLAN, Some(p)) => (raw, p),
                        _ => (kind, payload),
                    };
                    let es = checked_entries(k, hash, at, p, &r)?;
                    redo.take(&r, es, &mut rows, k, hash, at, p, None)?;
                }
                if kind == kinds::PLAN {
                    let from_fetch = fetched.contains(&batch_start);
                    if holder || from_fetch {
                        // a holder's plan (and a fetched one) reads its links over its whole
                        // batch, in any order, as the take's receive check reads an upload
                        // (`stream_source::check_typed_context`): it is checked at the batch's
                        // end
                        pending.push(hash);
                    } else {
                        let look = fold.look(self, false, batch_start, &batch);
                        let stored = stored.unwrap_or_default();
                        let p = self.checked_plan(&hash, raw, stored, &look, &carried)?;
                        fold.fold(&p, hash, false);
                    }
                    n += 1;
                }
            } else if kind == kinds::PLAN {
                // a plan is never removable: a dropped one is damage
                return Err(StoreError::corrupt_at(at));
            }
            r.note(kind, hash, at)?;
            redo.on_noted(&r, kind, &hash, &mut rows, derive)?;
            batch.push((kind, hash));
            Ok(())
        })?;
        // a batch the index holds past its last marker
        redo.finish(&r, &mut rows, derive)?;
        let from_fetch = fetched.contains(&batch_start);
        self.check_batch_plans(
            &mut pending,
            batch_start,
            &batch,
            from_fetch,
            &mut fold,
            &carried,
        )?;
        if !holder {
            for (view, h) in &fold.latest {
                let name = plan_ref(view);
                let named = self
                    .get_ref(&name)?
                    .map(|v| crate::index::hash_from(&v, "plan ref"))
                    .transpose()?;
                if named != Some(*h) {
                    return Err(StoreError::Decode(format!(
                        "plan ref {name:?} does not name the latest plan {h} of its view"
                    )));
                }
            }
            for (name, _) in self.refs_with_prefix(PLAN_REF)? {
                if !fold.latest.contains_key(&name[PLAN_REF.len()..]) {
                    return Err(StoreError::Decode(format!(
                        "plan ref {name:?} names no plan of its view"
                    )));
                }
            }
        }
        want.apply(&rows, upto)?;
        if !want
            .plan_rows()?
            .agrees_before(&self.index().plan_rows()?, upto)
        {
            return Err(StoreError::Decode(
                "the plan tables differ from the plan records; run rdy reindex".into(),
            ));
        }
        self.check_readiness_rows(&want, upto)?;
        self.check_dispute_rows(&want, upto)?;
        Ok(n)
    }

    /// Checks the plans `pending` of the batch at `batch_start`, whose frames are `batch`, by the
    /// holder's rules, in log order, each against the whole batch, and folds each in; `pending`
    /// is left empty.
    fn check_batch_plans(
        &self,
        pending: &mut Vec<Hash>,
        batch_start: Location,
        batch: &[(u8, Hash)],
        from_fetch: bool,
        fold: &mut PlanFold,
        carried: &HashMap<Hash, CarriedPlan>,
    ) -> Result<(), StoreError> {
        for hash in pending.drain(..) {
            let (raw, stored) = self.get_kind_raw(kinds::PLAN, &hash)?;
            let look = fold.look(self, true, batch_start, batch);
            let p = self.checked_plan(&hash, raw, &stored, &look, carried)?;
            fold.fold(&p, hash, from_fetch);
        }
        Ok(())
    }

    /// The plan `hash`, its stored frame `stored` of raw kind `raw`, decoded (a delta through the
    /// one plan fold over `look`) and checked: its own rules and its chain, bound proposal and
    /// seal against what `look` reads, with the frontier links of a `carried` chain deferred.
    fn checked_plan(
        &self,
        hash: &Hash,
        raw: u8,
        stored: &[u8],
        look: &CheckLookup<'_>,
        carried: &HashMap<Hash, CarriedPlan>,
    ) -> Result<Plan, StoreError> {
        // a whole version reads alone; a delta hydrates through the one plan fold
        let p = match plan_record::decode(raw, stored) {
            Ok((PlanRecord::Full(p), _)) => p,
            Ok((PlanRecord::Delta(_), _)) => {
                plan_record::fold(hash, &frames_of(look)).map_err(|e| match e {
                    FoldError::Store(StoreError::NotFound(_)) => {
                        StoreError::Decode(damage(hash, INVALID_CHAIN))
                    }
                    e => e.into_store(),
                })?
            }
            Err(_) => return Err(StoreError::Decode(damage(hash, INVALID_FIELDS))),
        };
        if let Some(reason) = invalid_record(&p) {
            return Err(StoreError::Decode(damage(hash, reason)));
        }
        if let Some(reason) = invalid_context_deferring(hash, &p, look, carried.get(hash).copied())?
        {
            return Err(StoreError::Decode(damage(hash, reason)));
        }
        Ok(p)
    }

    /// The carried PLAN chains of the project's history refs (the closed state link table,
    /// D-4PV25): for each ref's frontier, the seal of the frontier landing, then its `prev`
    /// chain back to and including the nearest Full record, at most `MAX_PLAN_DELTA_DEPTH`
    /// deltas and that record; each marked whether it is the Full record ([`CarriedPlan`]).
    /// The state take wrote these records before the history that holds their frontier links,
    /// so the chain is known for as long as its ref stands, complete or not. An incomplete
    /// ref's links may be absent, except in a full check (`StoreReader::full_history_reader`);
    /// a complete ref's links must all be held, and may stand in a later batch than the plan.
    /// Empty with no history ref, or when no frontier has a sealed plan. A record that does
    /// not read ends the walk: the plan checks report it.
    fn carried_plan_chain(&self) -> Result<HashMap<Hash, CarriedPlan>, StoreError> {
        let mut out: HashMap<Hash, CarriedPlan> = HashMap::new();
        for (_, history) in self.histories()? {
            let full_check = history.complete || self.is_full_history();
            let mut chain: HashMap<Hash, CarriedPlan> = HashMap::new();
            let mut at = self.plan_of_landing(&history.frontier, crate::closure::END_OF_LOG)?;
            while let Some(h) = at {
                if chain.len() > rdy_model::plan_encoding::MAX_PLAN_DELTA_DEPTH
                    || chain.contains_key(&h)
                {
                    break;
                }
                let Ok((version, body)) = self.get_versioned_body(kinds::PLAN, &h) else {
                    break;
                };
                let (full, next) = match plan_record::decode_body(version, &body) {
                    Ok((PlanRecord::Full(_), _)) => (true, None),
                    Ok((PlanRecord::Delta(d), _)) => (false, PlanRecord::Delta(d).prev()),
                    Err(_) => break,
                };
                chain.insert(h, CarriedPlan { full, full_check });
                at = next;
            }
            // a record two chains carry takes the stricter rule: no link deferred
            for (h, c) in chain {
                out.entry(h)
                    .and_modify(|o| o.full_check |= c.full_check)
                    .or_insert(c);
            }
        }
        Ok(out)
    }

    /// The starts of the project batches in `from..upto` that a fetch or a fork's take wrote:
    /// each holds a ref update that `redaction_io::marks_fetched` reads as fetched (D-KE83X: a
    /// fetch's batch holds the fetched records and the sync state, and moves no other ref). A
    /// batch starts at `from` or after a commit marker, as in [`StoreReader::check_plans`].
    fn fetched_batches(
        &self,
        from: Location,
        upto: Location,
    ) -> Result<BTreeSet<Location>, StoreError> {
        let mut out = BTreeSet::new();
        let mut start: Option<Location> = None;
        let mut marked = false;
        self.for_each_record_from(from, upto, |at, frame, _| {
            let (raw, payload) = match frame {
                StoredFrame::Present { kind, payload, .. } => (kind, Some(payload)),
                StoredFrame::Dropped { kind, .. } => (kind, None),
            };
            let kind = crate::codec::logical_kind(raw);
            if kind == kinds::BATCH_COMMIT {
                if let (true, Some(s)) = (marked, start) {
                    out.insert(s);
                }
                start = None;
                marked = false;
                return Ok(());
            }
            start.get_or_insert(at);
            // read as the header pass reads it (`redaction_io`)
            if kind == kinds::REF_UPDATE
                && let Some(b) = payload
                && let Ok(u) = crate::store::decode::<kinds::RefUpdate>(b)
                && crate::redaction_io::marks_fetched(&u)
            {
                marked = true;
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// The readiness rows (rg2) and the dispute rows (ap2) that the frame at `at` gives, as the
    /// index's own entries give them (`crate::store::briefed_entry`,
    /// `crate::store::assessment_entry`, `crate::store::dispute_entry`,
    /// `crate::store::resolution_entry`): a CHANGE whose links record a briefing, kept or removed
    /// (its residue keeps its links), an ASSESSMENT's version, a DISPUTE's landing and a
    /// DISPUTE_RESOLUTION's dispute. A record that does not decode gives none here: the frame and
    /// carried-record checks report it.
    fn readiness_entries(
        &self,
        raw: u8,
        hash: Hash,
        at: Location,
        payload: Option<&[u8]>,
        residue: Option<Hash>,
    ) -> Result<Vec<IndexEntry>, StoreError> {
        let kind = crate::codec::logical_kind(raw);
        if !matches!(
            kind,
            kinds::CHANGE | kinds::ASSESSMENT | kinds::DISPUTE | kinds::DISPUTE_RESOLUTION
        ) {
            return Ok(vec![]);
        }
        let Some(payload) = payload else {
            // a removed change keeps its links in its residue
            let links = match residue {
                Some(r) if kind == kinds::CHANGE => match self.residue(&r)? {
                    rdy_model::RedactionResidue::Change(c) => Some(c.links),
                    _ => None,
                },
                _ => None,
            };
            return Ok(links
                .and_then(|l| crate::store::briefed_entry(&l, at))
                .into_iter()
                .collect());
        };
        let Ok(o) = crate::codec::split(raw, payload) else {
            return Ok(vec![]);
        };
        Ok(match kind {
            kinds::CHANGE => crate::codec::decode_split::<rdy_model::Change>(&o)
                .ok()
                .and_then(|c| crate::store::briefed_entry(&c.links, at))
                .into_iter()
                .collect(),
            kinds::DISPUTE => crate::store::dispute_entry(hash, at, &o)
                .ok()
                .into_iter()
                .collect(),
            kinds::DISPUTE_RESOLUTION => crate::store::resolution_entry(hash, at, &o)
                .ok()
                .into_iter()
                .collect(),
            _ => crate::store::assessment_entry(hash, at, &o)
                .ok()
                .into_iter()
                .collect(),
        })
    }

    /// The two dispute tables agree with `want`, the rows the log before `upto` gives: the
    /// tables' rows before `upto` are exactly `want`'s. Otherwise `the dispute tables differ from
    /// the dispute records; run rdy reindex`.
    fn check_dispute_rows(
        &self,
        want: &crate::index::Index,
        upto: Location,
    ) -> Result<(), StoreError> {
        if self.index().dispute_rows()?.before(upto) != want.dispute_rows()? {
            return Err(StoreError::Decode(
                "the dispute tables differ from the dispute records; run rdy reindex".into(),
            ));
        }
        Ok(())
    }

    /// The assessment table and the first briefed change agree with `want`, the rows the log
    /// before `upto` gives: the table's rows before `upto` are exactly `want`'s, and the first
    /// briefed change is `want`'s (none in `want` allows only one at or after `upto`, a live
    /// writer's). Otherwise `the assessment table differs from the assessment records; run rdy
    /// reindex` or `the first briefed change differs from the change records; run rdy reindex`.
    fn check_readiness_rows(
        &self,
        want: &crate::index::Index,
        upto: Location,
    ) -> Result<(), StoreError> {
        let mut have = self.index().assessment_rows()?;
        have.retain(|(_, at), _| *at < upto);
        if have != want.assessment_rows()? {
            return Err(StoreError::Decode(
                "the assessment table differs from the assessment records; run rdy reindex".into(),
            ));
        }
        let first = self.index().first_briefed_change()?;
        let agrees = match want.first_briefed_change()? {
            Some(w) => first == Some(w),
            None => first.is_none_or(|at| at >= upto),
        };
        if !agrees {
            return Err(StoreError::Decode(
                "the first briefed change differs from the change records; run rdy reindex".into(),
            ));
        }
        Ok(())
    }
}

/// The rows of the four plan tables, decoded (`Index::plan_rows`).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PlanRows {
    /// landing -> (its seal, the seal's position)
    pub(crate) seals: BTreeMap<Hash, (Hash, Location)>,
    /// (decision, its landing's position) -> (the seal, the seal's position)
    pub(crate) decisions: BTreeMap<(BlockId, Location), (Hash, Location)>,
    /// proposal version -> (its bound plan, the plan's position)
    pub(crate) proposals: BTreeMap<Hash, (Hash, Location)>,
    /// (block, cause) -> the latest acceptance and its first clear
    pub(crate) deferrals: BTreeMap<(BlockId, BlockId), DeferralRow>,
}

impl PlanRows {
    /// Whether `have`, an index's rows, agrees with these rows (what the log before `upto`
    /// gives): every row of `have` whose source lies before `upto`, with a clear at or after
    /// `upto` read as none, is one of these, and these hold no other. A deferral row a writer
    /// replaced at or after `upto` cannot be compared, and is left out of both.
    pub(crate) fn agrees_before(&self, have: &PlanRows, upto: Location) -> bool {
        fn before<K: Ord + Clone>(
            m: &BTreeMap<K, (Hash, Location)>,
            upto: Location,
        ) -> BTreeMap<K, (Hash, Location)> {
            m.iter()
                .filter(|(_, (_, at))| *at < upto)
                .map(|(k, v)| (k.clone(), *v))
                .collect()
        }
        if before(&have.seals, upto) != self.seals
            || before(&have.decisions, upto) != self.decisions
            || before(&have.proposals, upto) != self.proposals
        {
            return false;
        }
        let mut want = self.deferrals.clone();
        for (k, row) in &have.deferrals {
            let Some(w) = want.remove(k) else {
                if row.source.at() < upto {
                    return false;
                }
                continue;
            };
            if row.source.at() >= upto {
                continue;
            }
            let seen = DeferralRow {
                cleared: row.cleared.filter(|c| *c < upto),
                ..*row
            };
            if seen != w {
                return false;
            }
        }
        want.is_empty()
    }
}
