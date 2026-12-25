//! Atomic landing (atom1): an optional acceptance change, the proposal's final version, the
//! snapshot, the landing, a `Rebase` op for every view the landing rebases (reb1) and the refs go
//! into the log as one batch, so a kill or a failed write leaves either all of them or none. A
//! landing that chooses an alternative (altw1) adds the set's chosen version and a `Close` op for
//! each other open member view to the same batch. A landing that lands redaction carriers ends
//! the same batch with one REDACTION_APPLY per request (D-CC90E: "It lands only with a human
//! approval"; D-600CW: the removal record stays in the log).
use crate::Store;
use crate::coord::{ALT_REF, chosen_reason};
use crate::error::StoreError;
use crate::kinds;
use crate::merge::{Conflict, MergeChange, merge_on_blocks};
use crate::redaction::PreparedRedactionApply;
use crate::state::{PreparedProposal, open_ref, proposal_ref, view_ref};
use crate::store::encode;
use crate::view::{ViewHead, ViewOp, ViewOpKind, decode_head};
use rdy_model::assessment::PolicyRef;
use rdy_model::plan::Plan;
use rdy_model::signature::Signature;
use rdy_model::{
    ActorRun, AltChoice, AltSet, AltStatus, ApprovalEvidence, Assurance, BlockId, Change,
    EvidenceKind, Hash, LandingRecord, Op, Proposal, Provenance, RelayEvidence,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// Who relayed a human's approval, and what the human said (FW-B9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relay {
    pub by: ActorRun,
    pub evidence: RelayEvidence,
}

/// The alternative a landing chooses (altw1): the set's stable id, the set version the approver
/// saw (still its latest and open, or the landing is refused), the chosen member view, and the
/// other member views to close instead of rebasing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AltLanding {
    pub set: Hash,
    pub prev: Hash,
    pub member: String,
    pub close: Vec<String>,
}

/// What to land: the proposal version the approver named, an optional acceptance change to add to
/// it, the approver, the alternative chosen (if any), the relay that carried the approval (if
/// any), how the approval was obtained (if recorded) and the stored assessment of the approved
/// version the landing records (D-SDSV2; if any).
#[derive(Clone, Debug)]
pub struct LandRequest {
    pub proposal: Hash,
    pub accept: Option<Change>,
    pub approver: Provenance,
    pub alt: Option<AltLanding>,
    pub relay: Option<Relay>,
    pub evidence: Option<ApprovalEvidence>,
    pub assessment: Option<Hash>,
}

/// One view a landing rebased: the changes that dropped out of it (they landed) and the conflicts
/// its remaining changes have with the new canon on the blocks the landing touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebasedView {
    pub view: String,
    pub dropped: Vec<Hash>,
    pub conflicts: Vec<Conflict>,
}

/// A landing built by [`Store::prepare_land`] and not yet written: its frames, its landing
/// record and hash, and the outcome its write reports. Its frames are private: only
/// [`Store::commit_land`] writes them, with the signatures of its landing.
#[derive(Debug)]
pub struct PreparedLanding {
    pub(crate) items: Vec<(u8, Vec<u8>)>,
    applies: Option<PreparedRedactionApply>,
    pub(crate) landing: LandingRecord,
    pub(crate) hash: Hash,
    outcome: LandOutcome,
    /// Whether [`Store::plan_landing`] added the landing's plans.
    planned: bool,
    /// A re-affirmation card's landing (D-CQMA4): its internal view's name and head after the
    /// landing's rebase, and whether [`Store::close_reaffirm_view`] closed it. None for every
    /// other landing.
    pub(crate) fresh: Option<FreshLanding>,
}

/// The internal view of a prepared re-affirmation landing.
#[derive(Debug)]
pub(crate) struct FreshLanding {
    view: String,
    head: ViewHead,
    pub(crate) closed: bool,
    /// Whether it is an adopt answer's landing (repo links), not a re-affirmation card's.
    pub(crate) adopt: bool,
    /// Whether [`Store::answer_adopt_landing`] added its Adopt answer.
    pub(crate) answered: bool,
}

/// What a landing is built on: a proposal version the store holds, or the in-memory proposal of a
/// re-affirmation card ([`Store::prepare_reaffirm_propose`]), whose frames start the batch.
enum LandBase {
    Stored,
    Fresh(Box<PreparedProposal>),
}

impl PreparedLanding {
    /// The landing record the commit writes.
    pub fn landing(&self) -> &LandingRecord {
        &self.landing
    }

    /// The hash of that landing record.
    pub fn hash(&self) -> Hash {
        self.hash
    }

    /// The proposal version the landing lands: the request's, or the final version an
    /// acceptance change gives it.
    pub fn landed_version(&self) -> Hash {
        self.outcome.proposal
    }

    /// Whether the landing writes a final version of its own (an acceptance change).
    pub fn writes_final_version(&self) -> bool {
        self.outcome.accept.is_some()
    }
}

/// What a landing wrote: the landing, the proposal version it landed (the request's when there is
/// no acceptance change), the acceptance change's id, every view it rebased, in `view/` ref
/// order (the proposing view included), the alternative set's chosen version (with `alt`), and
/// the member views it closed, in `view/` ref order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandOutcome {
    pub landing: Hash,
    pub proposal: Hash,
    pub accept: Option<Hash>,
    pub rebased: Vec<RebasedView>,
    pub alt_version: Option<Hash>,
    pub closed: Vec<String>,
}

impl Store {
    /// Lands `req.proposal` in one write (atom1). The version must be its proposal's latest
    /// (`proposal/<stable>`), or it is `ProposalMoved`. With an acceptance change, the change is
    /// committed to the proposal's view and a final proposal version (the request's changes then
    /// the acceptance) is what lands; `approved_version` stays the version the approver named.
    /// The same batch rebases the proposing view (always, pinned or closed or not) and every other
    /// view that is open, unpinned and non-empty onto the landing (reb1). With `req.alt`, the set
    /// version named must still be the set's latest and open; the landing records the choice, the
    /// set's next version is `Chosen` by it, and each member view in `alt.close` other than the
    /// proposing one is closed (when open, pinned or empty too) instead of rebased (altw1).
    ///
    /// When the landing lands redaction carriers (changes the carrier-to-request map names), the
    /// landing names their requests in `checks` (sorted), and the store checks them before
    /// anything is written (`prepare_redaction_apply`): `checks` is exactly those requests, a
    /// person's approval (`RedactionHuman` otherwise), each carrier in the proposing view's history
    /// (`Refused`), each request's targets against its frozen manifest (`Refused`), each span and
    /// residue (`RedactionCorrupt`), and every physical copy of the selected content covered: an
    /// unlisted copy before the request is `RedactionCorrupt`, one written after it
    /// `RedactionStale`. The batch then ends with one REDACTION_APPLY per request, in
    /// request-hash order, after the landing and the refs. Unheld, the checked apply writer seals
    /// it and finishes the removal before this returns; a failure after its sync never truncates
    /// the batch and leaves the handle pending. Held, the frames join the open batch, which
    /// takes no more writes; no mask is active and nothing is erased until its seal, which may
    /// append the TRANSITION last. A pre-seal preview reads through
    /// `Store::redaction_preview_reader`.
    pub fn land_atomic(&mut self, req: LandRequest) -> Result<LandOutcome, StoreError> {
        self.ensure_writable()?;
        let prepared = self.prepare_land(req)?;
        self.commit_land(prepared, &[])
    }

    /// The landing `land_atomic` would write for `req`, prepared without writing anything: every
    /// check of `land_atomic` runs, and the frames, the landing record and the outcome are built
    /// against the store as it is now. [`Store::commit_land`] writes them. The preparation stays
    /// current only while the log does not move: a caller that releases the writer between the
    /// two checks the log position itself.
    pub fn prepare_land(&self, req: LandRequest) -> Result<PreparedLanding, StoreError> {
        self.prepare_land_with(req, &|_| {})
    }

    /// [`Store::prepare_land`] with `alter` run on the landing record before the redaction
    /// applies are checked: the store's own refusals of a forged record are then testable.
    #[doc(hidden)]
    pub fn prepare_land_altered_for_tests(
        &self,
        req: LandRequest,
        alter: &dyn Fn(&mut LandingRecord),
    ) -> Result<PreparedLanding, StoreError> {
        self.prepare_land_with(req, alter)
    }

    fn prepare_land_with(
        &self,
        req: LandRequest,
        alter: &dyn Fn(&mut LandingRecord),
    ) -> Result<PreparedLanding, StoreError> {
        self.land_frames(LandBase::Stored, req, alter)
    }

    /// [`Store::prepare_land`] for a policy landing (D-ZWP7Q): `req.relay` and `req.evidence`
    /// None and `req.assessment` Some, else `Refused("a policy landing has no relay, no
    /// evidence, and an assessment")`. The record gets assurance `Policy` and `policy`, with the
    /// approver's (the agent's) provenance. The policy block version must be held (`NotFound`)
    /// and be a version of `policy.block` (the carried bindings: `record <landing> (kind 4):
    /// policy block id differs`). Writes nothing; [`Store::commit_land`] writes it.
    pub fn prepare_land_by_policy(
        &self,
        req: LandRequest,
        policy: PolicyRef,
    ) -> Result<PreparedLanding, StoreError> {
        if req.relay.is_some() || req.evidence.is_some() || req.assessment.is_none() {
            return Err(StoreError::Refused(
                "a policy landing has no relay, no evidence, and an assessment".into(),
            ));
        }
        if !self.has_kind(kinds::BLOCK, &policy.version)? {
            return Err(StoreError::NotFound(policy.version));
        }
        let prepared = self.prepare_land_with(req, &|l| {
            l.assurance = Assurance::Policy;
            l.policy = Some(policy.clone());
        })?;
        // the carried rules of the final record: its fields, then its policy block and its
        // assessment (`prepare_land` checked the assessment before the policy was set)
        let refuse =
            |reason| crate::carried_records::refusal(&prepared.hash, kinds::LANDING, reason);
        crate::carried_records::landing_local(&prepared.landing).map_err(refuse)?;
        let frame = crate::codec::item(kinds::LANDING, &prepared.landing)?;
        let key = crate::object_refs::ObjectKey {
            kind: kinds::LANDING,
            hash: prepared.hash,
        };
        let mut source = crate::state::PendingFrames {
            store: crate::carried_records::StoreObjects(self),
            batch: &prepared.items,
            last: &frame,
        };
        if let Some(reason) = crate::carried_records::validate_refs(&mut source, key)? {
            return Err(refuse(reason));
        }
        Ok(prepared)
    }

    /// The landing of a re-affirmation card (D-CQMA4, D-EJBPD), prepared without writing
    /// anything: the batch starts with `prepared`'s frames (the internal view's `Create` op, the
    /// members' change, its `Commit` op, the proposal and its bound plan), then the landing of
    /// that version as [`Store::prepare_land`] builds it, with every one of its checks (the
    /// evidence through the shared field rule), by `approver` with `relay` and `evidence`. The
    /// landing clears the proposal's `open/` ref in the same batch. [`Store::plan_landing`] then
    /// adds its seal and [`Store::close_reaffirm_view`] closes the view; [`Store::commit_land`]
    /// writes the batch only after both. `prepared` must come from
    /// [`Store::prepare_reaffirm_propose`] with its plan bound (`Refused` otherwise).
    pub fn prepare_reaffirm_land(
        &self,
        prepared: PreparedProposal,
        approver: Provenance,
        relay: Option<Relay>,
        evidence: Option<ApprovalEvidence>,
    ) -> Result<PreparedLanding, StoreError> {
        if prepared.fresh.as_ref().is_none_or(|f| f.adoption.is_some()) || prepared.plan.is_none() {
            return Err(StoreError::Refused(
                "a re-affirmation landing takes a re-affirmation proposal with its bound plan"
                    .into(),
            ));
        }
        let req = LandRequest {
            proposal: prepared.version(),
            accept: None,
            approver,
            alt: None,
            relay,
            evidence,
            assessment: None,
        };
        self.land_frames(LandBase::Fresh(Box::new(prepared)), req, &|_| {})
    }

    /// Closes the internal view of the re-affirmation landing `prepared` after its seal
    /// (D-CQMA4): a `Close` op after the landing's rebase of the view, by `by`, and the view's
    /// head ref, the batch's only write of it. Refused for any other landing, before the seal, or
    /// twice. Writes nothing.
    pub fn close_reaffirm_view(
        &self,
        prepared: &mut PreparedLanding,
        by: &Provenance,
    ) -> Result<(), StoreError> {
        let planned = prepared.planned;
        let Some(fresh) = prepared
            .fresh
            .as_mut()
            .filter(|f| !f.closed && !f.adopt && planned)
        else {
            return Err(StoreError::Refused(
                "only a sealed re-affirmation landing closes its view, once".into(),
            ));
        };
        let (op, _, head) = self.close_part(&fresh.view, &fresh.head, REAFFIRM_CLOSE_REASON, by);
        prepared.items.push(op);
        prepared
            .items
            .extend(self.ref_items_pub(vec![(view_ref(&fresh.view), encode(&head))]));
        fresh.head = head;
        fresh.closed = true;
        Ok(())
    }

    /// The landing of an adopt answer (repo links, D-8VJAZ), prepared without writing anything,
    /// as [`Store::prepare_reaffirm_land`] prepares a re-affirmation card's: the batch starts with
    /// `prepared`'s frames, then the landing of that version with every check of
    /// [`Store::prepare_land`], where the merge may make exactly the adoption's foreign pin moves
    /// on frozen decisions. The approval is the person's answer to the card: `evidence` is card or
    /// elicited evidence that names the card's hash and chooses [`crate::ADOPT_LABEL`]
    /// (`Refused` otherwise), local or relayed by `relay`. [`Store::plan_landing`] then adds its
    /// plans, [`Store::close_adopt_view`] closes the view and [`Store::answer_adopt_landing`] adds
    /// the Adopt answer; [`Store::commit_land`] writes the batch only with its view closed.
    /// `prepared` must come from [`Store::prepare_adopt_propose`] with its plan bound.
    pub fn prepare_adopt_land(
        &self,
        prepared: PreparedProposal,
        approver: Provenance,
        relay: Option<Relay>,
        evidence: ApprovalEvidence,
    ) -> Result<PreparedLanding, StoreError> {
        if prepared.fresh.as_ref().is_none_or(|f| f.adoption.is_none()) || prepared.plan.is_none() {
            return Err(StoreError::Refused(
                "an adopt landing takes an adopt proposal with its bound plan".into(),
            ));
        }
        if !matches!(evidence.kind, EvidenceKind::Card | EvidenceKind::Elicited)
            || evidence.card_hash.is_none()
            || evidence.choice.as_deref() != Some(crate::ADOPT_LABEL)
        {
            return Err(StoreError::Refused(
                "an adopt landing records the person's answer to the adopt card".into(),
            ));
        }
        let req = LandRequest {
            proposal: prepared.version(),
            accept: None,
            approver,
            alt: None,
            relay,
            evidence: Some(evidence),
            assessment: None,
        };
        self.land_frames(LandBase::Fresh(Box::new(prepared)), req, &|_| {})
    }

    /// Closes the internal view of the adopt landing `prepared` (repo links), after its plans
    /// when it has any: a `Close` op after the landing's rebase of the view, by `by`, and the
    /// view's head ref, the batch's only write of it. Refused for any other landing, or twice.
    /// Writes nothing.
    pub fn close_adopt_view(
        &self,
        prepared: &mut PreparedLanding,
        by: &Provenance,
    ) -> Result<(), StoreError> {
        let Some(fresh) = prepared.fresh.as_mut().filter(|f| !f.closed && f.adopt) else {
            return Err(StoreError::Refused(
                "only an adopt landing closes its view, once".into(),
            ));
        };
        let (op, _, head) = self.close_part(&fresh.view, &fresh.head, ADOPT_CLOSE_REASON, by);
        prepared.items.push(op);
        prepared
            .items
            .extend(self.ref_items_pub(vec![(view_ref(&fresh.view), encode(&head))]));
        fresh.head = head;
        fresh.closed = true;
        Ok(())
    }

    /// The landing of `base` that `req` names: [`Store::prepare_land`]'s checks and frames.
    fn land_frames(
        &self,
        base: LandBase,
        req: LandRequest,
        alter: &dyn Fn(&mut LandingRecord),
    ) -> Result<PreparedLanding, StoreError> {
        // 1. the proposal, and the version check: the request names its stable's latest version.
        // A re-affirmation card's version is new: its batch writes its first ref
        let (p, stable, fresh) = match base {
            LandBase::Stored => {
                let p = self.proposal(&req.proposal)?;
                let stable = p.stable.unwrap_or(req.proposal);
                let latest = match self.get_ref(&proposal_ref(&stable))? {
                    Some(b) => crate::index::hash_from(&b, "proposal ref")?,
                    None => {
                        return Err(StoreError::Decode(format!(
                            "proposal {stable} has no ref; run rdy reindex"
                        )));
                    }
                };
                if latest != req.proposal {
                    return Err(StoreError::ProposalMoved { stable, latest });
                }
                (p, stable, None)
            }
            LandBase::Fresh(prepared) => {
                let prepared = *prepared;
                (prepared.proposal.clone(), prepared.stable(), Some(prepared))
            }
        };
        // 1b. the relay and the evidence kind agree (FW-B9; D-CQMA4's local card evidence)
        check_evidence(req.relay.as_ref(), req.evidence.as_ref())?;
        // 1c. the alternative set: the version the approver saw is still its latest, and open
        let alt_prev = match &req.alt {
            Some(alt) => Some(self.alt_landing_check(alt)?),
            None => None,
        };
        // 2. the proposing view's head and included set
        let (head, included, mut items, fresh_change, adoption) = match fresh {
            None => (
                self.view_head(&p.view)?
                    .ok_or_else(|| StoreError::UnknownView(p.view.clone()))?,
                self.included(&p.view)?,
                vec![],
                None,
                None,
            ),
            Some(prepared) => {
                let f = prepared
                    .fresh
                    .expect("a re-affirmation landing's proposal has its view");
                (
                    f.head,
                    Arc::new(p.changes.clone()),
                    prepared.items,
                    Some(f.change),
                    f.adoption,
                )
            }
        };
        // 3. a change lands once
        for c in &p.changes {
            if let Some(l) = self.landing_of(c)? {
                return Err(StoreError::Decode(format!(
                    "change {c} already landed in {l}"
                )));
            }
        }
        // 4. the acceptance change, its commit op and the final proposal version
        let mut latest_ref = None;
        let mut final_changes = p.changes.clone();
        let mut accept_change = None;
        let (tip, final_id, aid) = match req.accept {
            Some(mut accept) => {
                let (frames, pos) = self.change_frames(&mut accept, Some(&p.view), &[])?;
                let aid = Hash::of(&frames[pos].1);
                items.extend(frames);
                let by = &accept.provenance;
                let commit = crate::codec::item_new(
                    kinds::VIEW_OP,
                    &ViewOp {
                        view: p.view.clone(),
                        prev: Some(head.head),
                        op: ViewOpKind::Commit { change: aid },
                        actor: by.actor.clone(),
                        run: by.run.clone(),
                        at_ms: by.at_ms,
                    },
                );
                let tip = Hash::of(&commit.1);
                items.push(commit);
                final_changes.push(aid);
                let fin = crate::codec::item_new(
                    kinds::PROPOSAL,
                    &Proposal {
                        stable: Some(stable),
                        prev: Some(req.proposal),
                        title: p.title.clone(),
                        view: p.view.clone(),
                        changes: final_changes.clone(),
                        alternative: p.alternative.clone(),
                        provenance: p.provenance.clone(),
                        canon_at: p.canon_at,
                        summary: p.summary.clone(),
                    },
                );
                let final_id = Hash::of(&fin.1);
                items.push(fin);
                latest_ref = Some((proposal_ref(&stable), final_id.0.to_vec()));
                accept_change = Some(accept);
                (tip, final_id, Some(aid))
            }
            None => (head.head, req.proposal, None),
        };
        // 5. canon after the landing
        let mut changes = match &fresh_change {
            Some(c) => vec![c.clone()],
            None => p
                .changes
                .iter()
                .map(|c| self.change(c))
                .collect::<Result<Vec<_>, _>>()?,
        };
        changes.extend(accept_change.iter().cloned());
        let (prev_head, prev_state) = (self.canon_head()?, self.canon_state()?);
        // an adopt answer's landing may make exactly its adoption's foreign pin moves on frozen
        // decisions (repo links, D-8VJAZ); every other landing passes none
        let state = self
            .merge_checked_with(&prev_state, &changes, adoption.as_ref())?
            .0
            .state;
        // the landing's `state` is the hash of the map's canonical SNAPSHOT bytes (encoding 0);
        // the SNAPSHOT itself is not written: the landing's delta (step 6c) records the map
        let sid = rdy_model::snapshot_map_id(&state.blocks);
        let legacy = crate::format::legacy_writer();
        if legacy {
            items.push(crate::codec::item_new(kinds::SNAPSHOT, &state));
        }
        // the previous landing's delta, the new delta's `base`: a store with landings and no
        // delta for its head needs the snapshot-delta upgrade before a landing
        let base = match prev_head {
            Some(h) if !legacy => Some(
                self.snapshot_delta_of(&h)?
                    .ok_or(StoreError::UpgradeRequired)?
                    .0,
            ),
            _ => None,
        };
        // 6. the landing. A removal landing names the requests of the carriers it lands in
        // `checks`, sorted and without repeats: its hash, and so a signed tag, commits to the
        // exact removal set (D-CC90E), and no other request of the same carrier can reuse the
        // approval. A landing with no carrier names nothing.
        let mut checks = vec![];
        for c in &final_changes {
            if let Some(r) = self.redaction_for_carrier(c)? {
                checks.push(r);
            }
        }
        checks.sort();
        checks.dedup();
        let mut landing = LandingRecord {
            proposal: final_id,
            prev: self.canon_head()?,
            state: sid,
            approved_by: req.approver.clone(),
            changes: final_changes.clone(),
            chosen: req.alt.as_ref().map(|a| AltChoice {
                set: a.set,
                member: a.member.clone(),
            }),
            checks,
            assurance: if req.relay.is_some() {
                Assurance::Relayed
            } else {
                Assurance::Local
            },
            relayed_by: req.relay.as_ref().map(|r| r.by.clone()),
            relay_evidence: req.relay.map(|r| r.evidence),
            approved_version: Some(req.proposal),
            rebased_from: vec![],
            evidence: req.evidence,
            assessment: req.assessment,
            policy: None,
            read_identity: None,
        };
        // the assessment it names: held, of the approved version and on an ancestor of the
        // canon it lands on (the carried bindings, `carried_records::validate_refs`)
        if let Some(h) = landing.assessment {
            if !self.has_kind(kinds::ASSESSMENT, &h)? {
                return Err(StoreError::NotFound(h));
            }
            let frame = crate::codec::item(kinds::LANDING, &landing)?;
            let key = crate::object_refs::ObjectKey {
                kind: kinds::LANDING,
                hash: Hash::of(&frame.1),
            };
            let mut source = crate::state::PendingFrames {
                store: crate::carried_records::StoreObjects(self),
                batch: &items,
                last: &frame,
            };
            if let Some(reason) = crate::carried_records::validate_refs(&mut source, key)? {
                return Err(crate::carried_records::refusal(
                    &key.hash,
                    kinds::LANDING,
                    reason,
                ));
            }
        }
        alter(&mut landing);
        // 6a. the redaction applies of the carriers it lands, checked before anything is written
        let applies =
            self.prepare_redaction_apply(&p.view, &included, &landing, accept_change.as_ref())?;
        let lframe = crate::codec::item(kinds::LANDING, &landing)?;
        let lid = Hash::of(&lframe.1);
        let landing_record = landing;
        items.push(lframe);
        // 6c. the landing's delta (D-RP6SM): made from the final landing hash, every field of
        // the record settled, and the previous landing's delta; written in the landing's batch,
        // after it. The merge ran once: the delta is the difference of its two maps
        if !legacy {
            let delta = rdy_model::diff_snapshots(lid, base, &prev_state.blocks, &state.blocks);
            debug_assert_eq!(delta.full, sid);
            items.push(crate::codec::item_new(kinds::SNAPSHOT_DELTA, &delta));
        }
        // 6b. the set's next version, chosen by this landing
        let mut alt_ref = None;
        let alt_version = match (&req.alt, alt_prev) {
            (Some(alt), Some(prev_version)) => {
                let next = crate::codec::item_new(
                    kinds::ALT_SET,
                    &AltSet {
                        stable: Some(alt.set),
                        prev: Some(alt.prev),
                        status: AltStatus::Chosen {
                            member: alt.member.clone(),
                            landing: lid,
                        },
                        provenance: req.approver.clone(),
                        ..prev_version
                    },
                );
                let id = Hash::of(&next.1);
                items.push(next);
                alt_ref = Some((format!("{ALT_REF}{}", alt.set), id.0.to_vec()));
                Some(id)
            }
            _ => None,
        };
        // 7. the scope: the proposing view, and every other open, unpinned, non-empty view. Each
        // drops the landed changes and records its conflicts with the new canon on the blocks
        // both it and the landing touch.
        let landed: HashSet<&Hash> = final_changes.iter().collect();
        let touched_l: BTreeSet<&BlockId> = changes
            .iter()
            .flat_map(|c| c.ops.iter().map(|op| op.block_id()))
            .collect();
        // the versions the acceptance change (or a re-affirmation card's change) writes have no
        // producer in the index until the write
        let unwritten = match (&accept_change, aid, &fresh_change) {
            (Some(a), Some(aid), _) => Some((a, aid)),
            (_, _, Some(c)) => p.changes.first().map(|cid| (c, *cid)),
            _ => None,
        };
        let accepted: HashMap<Hash, Hash> = match unwritten {
            Some((a, aid)) => a
                .ops
                .iter()
                .filter_map(|op| match op {
                    Op::Create { block } | Op::Update { block, .. } => {
                        Some((block.version_hash(), aid))
                    }
                    Op::Delete { .. } => None,
                })
                .collect(),
            None => HashMap::new(),
        };
        // A version's producer as the index will answer after this write: when no earlier landing
        // carries one of the version's producers itself, the ones this landing lands (the
        // acceptance change included) win, smallest hash first, as `Store::producer` breaks ties
        // within a landing. A producer that reads landed only through a replay does not beat
        // them. Otherwise an earlier landing's producer already wins, before the write and after
        // it.
        // A read error fails the landing: read as "no producer", it would settle canon's side.
        // `rebase_conflicts` asks this only for the versions its merge needs, and keeps each
        // answer in `producers` for the next view.
        let producer = |v: &Hash| -> Result<Option<Hash>, StoreError> {
            let all = self.index().producers(v)?;
            let mut carried_before = false;
            for c in &all {
                if let Some(l) = self.landing_of(c)?
                    && self.index().carries(&l, c)?
                {
                    carried_before = true;
                    break;
                }
            }
            if !carried_before {
                let mine = all
                    .iter()
                    .filter(|c| landed.contains(c))
                    .chain(accepted.get(v))
                    .min()
                    .copied();
                if mine.is_some() {
                    return Ok(mine);
                }
            }
            Ok(self.producer(v)?.or_else(|| accepted.get(v).copied()))
        };
        let mut producers: HashMap<Hash, Option<Hash>> = HashMap::new();
        // The delete that removed each block this landing touches and the new canon lacks, as
        // `deleters_at` will answer after this write: for a block canon held until now, this
        // landing's delete of it (smallest hash first, as `deleters_at` breaks ties within a
        // landing); otherwise the one that removed it as of the previous head.
        let mut rows = self.index().deleter_rows(
            touched_l
                .iter()
                .copied()
                .filter(|b| !state.blocks.contains_key(*b)),
        )?;
        let mut removed: HashMap<BlockId, Hash> = HashMap::new();
        rows.retain(|b, deletes| {
            if !prev_state.blocks.contains_key(b) {
                return true;
            }
            if let Some(d) = deletes
                .iter()
                .map(|(d, _)| d)
                .filter(|d| landed.contains(d))
                .min()
            {
                removed.insert(b.clone(), *d);
            }
            false
        });
        if let Some(h) = &prev_head {
            removed.extend(self.removers(rows, h)?);
        }
        let deleter = |b: &BlockId| removed.get(b).copied();
        // the sources of the replays this landing lands, to any depth: in the new state too
        let mut replayed = HashSet::new();
        for c in &changes {
            let mut next = c.links.replayed_from;
            while let Some(source) = next {
                if !replayed.insert(source) {
                    break;
                }
                next = match self.change(&source) {
                    Ok(s) => s.links.replayed_from,
                    Err(StoreError::NotFound(_)) => None,
                    Err(e) => return Err(e),
                };
            }
        }
        let mut rebased = vec![];
        let mut closed = vec![];
        let mut view_refs = vec![];
        // a re-affirmation card's internal view has no ref before this batch: it takes its place
        // in `view/` ref order, and its head ref is the close's to write
        let mut views = self.refs_with_prefix("view/")?;
        if fresh_change.is_some() {
            let name = view_ref(&p.view);
            let at = views.partition_point(|(n, _)| *n < name);
            views.insert(at, (name, vec![]));
        }
        let mut fresh_head = None;
        for (rname, value) in views {
            let name = rname.strip_prefix("view/").unwrap_or(&rname).to_string();
            let proposing = name == p.view;
            let (vhead, vincluded) = if proposing {
                let mut set = included.as_ref().clone();
                set.extend(aid);
                (head.clone(), set)
            } else {
                let h = decode_head(&name, &value)?;
                // a member the landing did not choose is closed, not rebased (altw1)
                if let Some(alt) = &req.alt
                    && alt.close.contains(&name)
                {
                    if !h.closed {
                        let reason = chosen_reason(&alt.set, &alt.member);
                        let (op, _, new_head) = self.close_part(&name, &h, &reason, &req.approver);
                        items.push(op);
                        view_refs.push((view_ref(&name), encode(&new_head)));
                        closed.push(name);
                    }
                    continue;
                }
                if h.closed || h.pinned || h.len == 0 {
                    continue;
                }
                let set = self.included_at(&name, &h)?.as_ref().clone();
                (h, set)
            };
            let (dropped, remaining): (Vec<Hash>, Vec<Hash>) =
                vincluded.into_iter().partition(|c| landed.contains(c));
            let conflicts = self.rebase_conflicts(
                &state,
                &remaining,
                &touched_l,
                &producer,
                &mut producers,
                &deleter,
                prev_head.as_ref(),
                &replayed,
            )?;
            let rebase = crate::codec::item_new(
                kinds::VIEW_OP,
                &ViewOp {
                    view: name.clone(),
                    prev: Some(if proposing { tip } else { vhead.head }),
                    op: ViewOpKind::Rebase {
                        landing: lid,
                        dropped: dropped.clone(),
                        remaining: remaining.clone(),
                        conflicts: conflicts.clone(),
                    },
                    actor: req.approver.actor.clone(),
                    run: req.approver.run.clone(),
                    at_ms: req.approver.at_ms,
                },
            );
            let last_write_ms = match (&accept_change, proposing) {
                (Some(a), true) => a.provenance.at_ms,
                _ => vhead.last_write_ms,
            };
            let new_head = ViewHead {
                head: Hash::of(&rebase.1),
                base: Some(lid),
                len: remaining.len() as u64,
                owner: vhead.owner,
                pinned: vhead.pinned,
                closed: vhead.closed,
                last_write_ms,
            };
            items.push(rebase);
            if proposing && fresh_change.is_some() {
                fresh_head = Some(new_head);
            } else {
                view_refs.push((view_ref(&name), encode(&new_head)));
            }
            rebased.push(RebasedView {
                view: name,
                dropped,
                conflicts,
            });
        }
        // 8. the refs: canon, the stable's latest version (step 4), the rebased and closed heads,
        // the alternative set's chosen version, and the view's open proposal closed when it is
        // this one
        let mut refs = vec![("canon".to_string(), lid.0.to_vec())];
        refs.extend(latest_ref);
        refs.extend(view_refs);
        refs.extend(alt_ref);
        let open = open_ref(&p.view);
        if fresh_change.is_some() || self.get_ref(&open)?.as_deref() == Some(&stable.0[..]) {
            refs.push((open, vec![]));
        }
        items.extend(self.ref_items_pub(refs));
        let fresh = match (fresh_change, fresh_head) {
            (Some(_), Some(head)) => Some(FreshLanding {
                view: p.view.clone(),
                head,
                closed: false,
                adopt: adoption.is_some(),
                answered: false,
            }),
            (Some(_), None) => {
                return Err(StoreError::Refused(
                    "the re-affirmation landing did not rebase its view".into(),
                ));
            }
            (None, _) => None,
        };
        Ok(PreparedLanding {
            fresh,
            planned: false,
            items,
            applies,
            landing: landing_record,
            hash: lid,
            outcome: LandOutcome {
                landing: lid,
                proposal: final_id,
                accept: aid,
                rebased,
                alt_version,
                closed,
            },
        })
    }

    /// Adds the landing's change plans to `prepared`'s batch (D-4JMPH, p-8D6ES), after its
    /// landing and refs and before its signatures: `bound`, the plan version bound to the final
    /// version an acceptance change gives the landing, then `seal`, the sealed version naming
    /// this landing, each with `plan/<view>` naming it. Each keeps every plan rule against the
    /// store and the batch before it (`Store::check_plan`): `bound` names the landed final
    /// version and has no seal (`plan <hash>: invalid proposal` or `invalid seal`); `seal` seals
    /// this landing (`invalid seal`). Writes nothing; a landing takes its plans once.
    pub fn plan_landing(
        &self,
        prepared: &mut PreparedLanding,
        bound: Option<&Plan>,
        seal: Option<&Plan>,
    ) -> Result<(), StoreError> {
        let refuse = |p: &Plan, reason: &str| {
            Err(StoreError::Refused(crate::plan::damage(
                &crate::plan::plan_hash(p),
                reason,
            )))
        };
        if let Some(b) = bound {
            if b.seal.is_some() {
                return refuse(b, crate::plan::INVALID_SEAL);
            }
            if prepared.planned
                || b.proposal != Some(prepared.outcome.proposal)
                || prepared.outcome.accept.is_none()
            {
                return refuse(b, crate::plan::INVALID_PROPOSAL);
            }
        }
        if let Some(sealed) = seal
            && (prepared.planned
                || sealed
                    .seal
                    .as_ref()
                    .is_none_or(|x| x.landing != prepared.hash))
        {
            return refuse(sealed, crate::plan::INVALID_SEAL);
        }
        let mut items = std::mem::take(&mut prepared.items);
        let mut add = |p: &Plan| -> Result<(), StoreError> {
            let (_, frames) = self.plan_frames(p, &items)?;
            items.extend(frames);
            Ok(())
        };
        let added = bound.into_iter().chain(seal).try_for_each(&mut add);
        prepared.items = items;
        added?;
        prepared.planned = bound.is_some() || seal.is_some();
        Ok(())
    }

    /// The id the landing's plan `plan` is stored under when [`Store::plan_landing`] adds it to
    /// `prepared`'s batch now: its prepared frame's hash (`Store::prepare_plan` against the
    /// batch as it stands), a delta's or a whole version's. A seal's `prev` names the bound
    /// version by it. The later preparation is deterministic, so it gives the same id. Writes
    /// nothing; a broken rule is the plan check's refusal.
    pub fn prepare_landing_plan_id(
        &self,
        prepared: &PreparedLanding,
        plan: &Plan,
    ) -> Result<Hash, StoreError> {
        Ok(self.prepare_plan(plan, &prepared.items)?.frame.hash())
    }

    /// Writes the landing `prepared` holds, with `signatures` (each of its landing, D-1Z951) in
    /// the same batch: after the landing, the refs and its plans, before any REDACTION_APPLY. A
    /// failed write writes nothing. With no signatures this is the write `land_atomic` makes.
    pub fn commit_land(
        &mut self,
        prepared: PreparedLanding,
        signatures: &[Signature],
    ) -> Result<LandOutcome, StoreError> {
        self.ensure_writable()?;
        let PreparedLanding {
            mut items,
            applies,
            hash: lid,
            outcome,
            fresh,
            ..
        } = prepared;
        // a re-affirmation card's landing is written only whole: sealed, its view closed
        if fresh.as_ref().is_some_and(|f| !f.closed && !f.adopt) {
            return Err(StoreError::Refused(
                "a re-affirmation landing is written only with its view closed".into(),
            ));
        }
        // an adopt answer's landing too: its view closed and its Adopt answer in the batch
        if fresh.is_some_and(|f| f.adopt && !(f.closed && f.answered)) {
            return Err(StoreError::Refused(
                "an adopt landing is written only with its view closed and its answer".into(),
            ));
        }
        items.extend(crate::signature::frames(signatures)?);
        // 9. one write. With applies, one REDACTION_APPLY per request (in request-hash order)
        // ends the data frames. Unheld, the checked apply writer validates the batch with the log,
        // seals it and finishes the removal before it returns; held, the frames join the open
        // batch without activating their masks, and its seal (which may add the TRANSITION last)
        // validates, activates and finishes.
        match applies {
            Some(applies) => {
                items.extend(applies.frames(lid));
                if self.held() {
                    self.write_guarded(items)?;
                } else {
                    self.seal_apply_batch(items)?;
                }
            }
            None => {
                // the prepared frames hold only typed records: its plans are the plan writer's
                crate::redaction::refuse_redaction_kinds(&items)?;
                self.write_guarded(items)?;
            }
        }
        Ok(outcome)
    }

    /// Test hook: writes the landing record `rec` as it is (a test's forged landing), and, in a
    /// store that lists `snapshot_delta`, its delta in the same batch, so the forged history
    /// stays structurally valid and a test's own defect is the one a check finds. The delta's
    /// base is the delta of `rec.prev` (held); its map is `rec.state`'s, read from a held
    /// SNAPSHOT or from a held landing of the same state (`NotFound(state)` when neither is
    /// held). Returns the landing's hash. No CLI, MCP, config or environment path reaches it.
    #[doc(hidden)]
    pub fn put_landing_for_tests(&mut self, rec: &LandingRecord) -> Result<Hash, StoreError> {
        let frame = crate::codec::item(kinds::LANDING, rec)?;
        let lid = Hash::of(&frame.1);
        let mut items = vec![frame];
        if self.features().has(crate::format::FEATURE_SNAPSHOT_DELTA) {
            let map = match self.get_typed::<rdy_model::StateSnapshot>(kinds::SNAPSHOT, &rec.state)
            {
                Ok(s) => s.blocks,
                Err(StoreError::NotFound(_)) => {
                    let mut found = None;
                    for (h, other) in self.project_landings()? {
                        if other.state == rec.state {
                            found = Some(self.snapshot_at(&h)?.blocks);
                            break;
                        }
                    }
                    found.ok_or(StoreError::NotFound(rec.state))?
                }
                Err(e) => return Err(e),
            };
            let (base, before) = match rec.prev {
                Some(p) => (
                    self.snapshot_delta_of(&p)?.map(|(d, _)| d),
                    self.snapshot_at(&p)?.blocks,
                ),
                None => (None, Default::default()),
            };
            let delta = rdy_model::diff_snapshots(lid, base, &before, &map);
            items.push(crate::codec::item_new(kinds::SNAPSHOT_DELTA, &delta));
        }
        self.write(items)?;
        Ok(lid)
    }

    /// The set version a landing that chooses `alt` builds on: `alt.prev` must be the latest
    /// version of `alt/<set>` and open. Writes nothing.
    fn alt_landing_check(&self, alt: &AltLanding) -> Result<AltSet, StoreError> {
        let moved = || {
            StoreError::Decode(format!(
                "alternative set {} moved or is no longer open; read it again",
                alt.set
            ))
        };
        let latest = match self.get_ref(&format!("{ALT_REF}{}", alt.set))? {
            Some(b) => crate::index::hash_from(&b, "alternative set ref")?,
            None => return Err(moved()),
        };
        if latest != alt.prev {
            return Err(moved());
        }
        let version = self.alt_set(&alt.prev)?;
        if version.status != AltStatus::Open {
            return Err(moved());
        }
        Ok(version)
    }

    /// The conflicts a view's `remaining` changes have with canon's new `state`, on the blocks
    /// both they and the landing (`touched_l`) touch: none when they share no block, so the merge
    /// work is O(touched). `producer` reads a version's producer, and `producers` keeps the
    /// answers across views; a read error fails the call. `prev_head` is canon's head before
    /// this landing, and `replayed` the sources of the changes it lands: the merge leaves both
    /// kinds out (`leave_out_sources`).
    #[allow(clippy::too_many_arguments)]
    fn rebase_conflicts(
        &self,
        state: &rdy_model::StateSnapshot,
        remaining: &[Hash],
        touched_l: &BTreeSet<&BlockId>,
        producer: &dyn Fn(&Hash) -> Result<Option<Hash>, StoreError>,
        producers: &mut HashMap<Hash, Option<Hash>>,
        deleter: &dyn Fn(&BlockId) -> Option<Hash>,
        prev_head: Option<&Hash>,
        replayed: &HashSet<Hash>,
    ) -> Result<Vec<Conflict>, StoreError> {
        if remaining.is_empty() {
            return Ok(vec![]);
        }
        let rest = remaining
            .iter()
            .map(|c| self.change(c))
            .collect::<Result<Vec<_>, _>>()?;
        let isect: BTreeSet<BlockId> = rest
            .iter()
            .flat_map(|c| c.ops.iter().map(|op| op.block_id()))
            .filter(|b| touched_l.contains(b))
            .cloned()
            .collect();
        if isect.is_empty() {
            return Ok(vec![]);
        }
        let mut input: Vec<MergeChange<'_>> = rest
            .iter()
            .zip(remaining)
            .map(|(c, id)| MergeChange {
                id: *id,
                deps: &c.deps,
                ops: &c.ops,
                is_replay: c.is_replay_like(),
            })
            .collect();
        // a replay that landed before this landing did so at or before the previous head. The
        // ones this landing lands are in `replayed`. A block the new state lacks was deleted
        // by this landing, or before it
        let created = input
            .iter()
            .flat_map(|c| c.ops)
            .filter(|op| op.base().is_none())
            .map(|op| op.block_id());
        let before = self.merge_deleters(prev_head, state, created)?;
        self.leave_out_sources(
            state,
            prev_head,
            replayed,
            &|b| deleter(b).is_some() || before.contains_key(b),
            &mut input,
        )?;
        // the merge asks only for canon's versions of `isect`: read them first, so a read error
        // fails here and is never read as "no producer"
        for v in isect.iter().filter_map(|b| state.blocks.get(b)) {
            if !producers.contains_key(v) {
                producers.insert(*v, producer(v)?);
            }
        }
        let known = |v: &Hash| producers.get(v).copied().flatten();
        let order_only = self.order_only_pairs(state, input.iter().flat_map(|c| c.ops));
        Ok(merge_on_blocks(
            state,
            &input,
            &known,
            deleter,
            &|v, op| order_only.holds(v, op),
            &isect,
        )
        .conflicts)
    }
}

/// One landing of a pull replay (D-QCE8M, D-NME32): the source landing L, its new changes in
/// L's order (each with `links.replayed_from` set to its source), the fresh ASSESSMENT of L's
/// approved version at the new base, and the policy version that accepts the new landing there
/// (only for a policy landing).
#[derive(Clone, Debug)]
pub struct ReplayLanding {
    pub source: Hash,
    pub changes: Vec<Change>,
    pub assessment: rdy_model::assessment::AssessmentV2,
    pub policy: Option<PolicyRef>,
}

/// A pull replay's new landing L′, built by [`Store::prepare_replay_landing`] and not yet
/// written: its frames, its record and hash, its new change ids, its assessment's hash and how
/// many signatures it carries.
#[derive(Debug)]
pub struct PreparedReplay {
    items: Vec<(u8, Vec<u8>)>,
    landing: LandingRecord,
    hash: Hash,
    changes: Vec<Hash>,
    assessment: Hash,
    signatures: usize,
}

impl PreparedReplay {
    /// The new landing record.
    pub fn landing(&self) -> &LandingRecord {
        &self.landing
    }

    /// Its hash.
    pub fn hash(&self) -> Hash {
        self.hash
    }

    /// The new changes, in the source's order.
    pub fn changes(&self) -> &[Hash] {
        &self.changes
    }

    /// The fresh assessment the batch writes.
    pub fn assessment(&self) -> Hash {
        self.assessment
    }

    /// How many signatures of the source the new landing carries.
    pub fn signatures(&self) -> usize {
        self.signatures
    }
}

/// What a replay's merge onto canon gives: the new state, or the conflict that stops it.
#[derive(Clone, Debug)]
pub enum ReplayMerge {
    Clean(rdy_model::StateSnapshot),
    Conflict(String),
}

impl Store {
    /// The state `changes` give on canon now (a pull replay's new base): the merge and its rules
    /// of an ordinary landing (`merge_checked`). A stale base, a block deleted or created since,
    /// and an edit of a frozen decision are the conflict that stops the replay, with the store's
    /// own text; any other error fails the call. Writes nothing.
    pub fn replay_merge(&self, changes: &[Change]) -> Result<ReplayMerge, StoreError> {
        let canon = self.canon_state()?;
        match self.merge_checked_with(&canon, changes, None) {
            Ok((merged, _)) => Ok(ReplayMerge::Clean(merged.state)),
            Err(
                e @ (StoreError::StaleBase { .. }
                | StoreError::DeletedSince(_)
                | StoreError::AlreadyExists(_)
                | StoreError::Frozen(_)),
            ) => Ok(ReplayMerge::Conflict(e.to_string())),
            Err(e) => Err(e),
        }
    }

    /// The new landing L′ of a pull replay of landing `req.source` (D-NME32), on canon now, with
    /// `state` from [`Store::replay_merge`], prepared without writing anything. L′ copies L's
    /// `proposal`, `approved_version`, `approved_by`, `assurance`, `relayed_by`,
    /// `relay_evidence`, `evidence`, `chosen` and `checks`; its `prev` is canon now, its
    /// `changes` the new changes, its `state` the new state and its `rebased_from` `[L]`. Its
    /// `assessment` names the fresh assessment when L's is set, else none, and its `policy` is
    /// `req.policy`, which a policy landing needs and any other refuses. The batch holds the new
    /// changes (with the block versions they write), the assessment, L′, its SNAPSHOT_DELTA, a
    /// copy of each of L's signatures with the subject L′ and unchanged statement and signature
    /// bytes (D-8ZEHP), and `canon` naming L′. A landing whose `checks` name a removal request is
    /// refused (D-HVZC9): no apply could name L′.
    pub fn prepare_replay_landing(
        &self,
        req: ReplayLanding,
        state: rdy_model::StateSnapshot,
    ) -> Result<PreparedReplay, StoreError> {
        let source = self.landing(&req.source)?;
        if !source.checks.is_empty() {
            return Err(StoreError::Refused(format!(
                "landing {} applies a removal: it does not replay",
                req.source
            )));
        }
        if source.policy.is_some() != req.policy.is_some() {
            return Err(StoreError::Refused(
                "a replayed landing names a policy exactly when its source does".into(),
            ));
        }
        let prev = self.canon_head()?;
        let prev_state = self.canon_state()?;
        let mut items: Vec<(u8, Vec<u8>)> = vec![];
        let mut ids = Vec::with_capacity(req.changes.len());
        for change in &req.changes {
            if change.links.replayed_from.is_none() {
                return Err(StoreError::Decode(
                    "prepare_replay_landing: a change is no replay".into(),
                ));
            }
            self.refuse_copy_of(change)?;
            for op in &change.ops {
                if let Op::Create { block } | Op::Update { block, .. } = op {
                    items.push(crate::codec::item_new(kinds::BLOCK, block));
                }
            }
            let item = crate::codec::item(kinds::CHANGE, change)?;
            ids.push(Hash::of(&item.1));
            items.push(item);
        }
        let assessment = crate::codec::item_new(kinds::ASSESSMENT, &req.assessment);
        let aid = Hash::of(&assessment.1);
        self.check_carried::<rdy_model::assessment::AssessmentV2>(&assessment, &items)?;
        items.push(assessment);
        let sid = rdy_model::snapshot_map_id(&state.blocks);
        let legacy = crate::format::legacy_writer();
        if legacy {
            items.push(crate::codec::item_new(kinds::SNAPSHOT, &state));
        }
        let base = match prev {
            Some(h) if !legacy => Some(
                self.snapshot_delta_of(&h)?
                    .ok_or(StoreError::UpgradeRequired)?
                    .0,
            ),
            _ => None,
        };
        let landing = LandingRecord {
            proposal: source.proposal,
            prev,
            state: sid,
            approved_by: source.approved_by.clone(),
            changes: ids.clone(),
            chosen: source.chosen.clone(),
            checks: source.checks.clone(),
            assurance: source.assurance,
            relayed_by: source.relayed_by.clone(),
            relay_evidence: source.relay_evidence.clone(),
            approved_version: source.approved_version,
            rebased_from: vec![req.source],
            evidence: source.evidence.clone(),
            assessment: source.assessment.map(|_| aid),
            policy: req.policy,
            read_identity: None,
        };
        // the carried rules of the record: its fields, its policy block, and the assessment it
        // names (held, of the approved version, on an ancestor), read from this batch first
        let frame = crate::codec::item(kinds::LANDING, &landing)?;
        let lid = Hash::of(&frame.1);
        let refuse = |reason| crate::carried_records::refusal(&lid, kinds::LANDING, reason);
        crate::carried_records::landing_local(&landing).map_err(refuse)?;
        let key = crate::object_refs::ObjectKey {
            kind: kinds::LANDING,
            hash: lid,
        };
        let mut pending = crate::state::PendingFrames {
            store: crate::carried_records::StoreObjects(self),
            batch: &items,
            last: &frame,
        };
        if let Some(reason) = crate::carried_records::validate_refs(&mut pending, key)? {
            return Err(refuse(reason));
        }
        items.push(frame);
        if !legacy {
            let delta = rdy_model::diff_snapshots(lid, base, &prev_state.blocks, &state.blocks);
            items.push(crate::codec::item_new(kinds::SNAPSHOT_DELTA, &delta));
        }
        let mut carried = vec![];
        for g in self.signatures_of(&req.source)? {
            let record = self.signature(&g)?;
            carried.push(Signature {
                subject: lid,
                ..record
            });
        }
        let signatures = carried.len();
        items.extend(crate::signature::frames(&carried)?);
        items.extend(self.ref_items_pub(vec![("canon".to_string(), lid.0.to_vec())]));
        Ok(PreparedReplay {
            items,
            landing,
            hash: lid,
            changes: ids,
            assessment: aid,
            signatures,
        })
    }

    /// Writes the replayed landing `prepared` into the open batch of a pull's second batch (or
    /// as a batch of its own when held batches are off). A failed write writes nothing of it.
    pub fn commit_replay_landing(&mut self, prepared: PreparedReplay) -> Result<Hash, StoreError> {
        self.ensure_writable()?;
        crate::redaction::refuse_redaction_kinds(&prepared.items)?;
        self.write_guarded(prepared.items)?;
        Ok(prepared.hash)
    }

    /// Writes the refs `refs` (`replaced/` marks) and the canon sync state `canon` of remote
    /// `remote` that end a pull's second batch, in that batch (D-3RSCW: the second batch writes
    /// `applied` with the canon or view move). Each ref keeps its rules.
    pub fn write_pull_refs(
        &mut self,
        remote: &str,
        canon: crate::sync_state::SyncCanon,
        mut refs: Vec<(String, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        self.ensure_writable()?;
        if !crate::sync_state::is_remote(remote) {
            return Err(StoreError::Refused(format!(
                "{remote:?} is not a remote name"
            )));
        }
        refs.push((
            crate::sync_state::canon_ref(remote),
            crate::sync_state::SyncValue::Canon(canon).encode(),
        ));
        let items = self.ref_items_pub(refs);
        self.write_refs_as(items, crate::holder::RefWrite::Sync)
            .map(|_| ())
    }

    /// Moves `canon` to the held landing `tip` (a pull's take of the hub tip), in the open batch
    /// of a pull's second batch: the landed rows follow it in the same index commit (D-QCE8M).
    pub fn move_project_canon(&mut self, tip: Hash) -> Result<(), StoreError> {
        self.ensure_writable()?;
        if !self.has_kind(kinds::LANDING, &tip)? {
            return Err(StoreError::NotFound(tip));
        }
        let items = self.ref_items_pub(vec![("canon".to_string(), tip.0.to_vec())]);
        self.write_guarded(items).map(|_| ())
    }
}

/// The reason of the `Close` op of a re-affirmation card's internal view.
pub const REAFFIRM_CLOSE_REASON: &str = "the re-affirmation card landed";

/// The reason of the `Close` op of an adopt answer's internal view (repo links).
pub const ADOPT_CLOSE_REASON: &str = "the adopt card landed";

/// A relayed landing carries a relay kind of evidence (card or text); an elicited approval is the
/// human's own answer and has no relay (FW-B9, D4). A landing with no relay records card evidence
/// with its card hash ([`crate::local_card_evidence_allowed`], the field rule fsck shares).
fn check_evidence(
    relay: Option<&Relay>,
    evidence: Option<&ApprovalEvidence>,
) -> Result<(), StoreError> {
    match (relay, evidence) {
        (None, Some(e)) if crate::local_card_evidence_allowed(e) => Ok(()),
        (Some(_), None) => Err(StoreError::Decode(
            "a relayed landing needs its evidence kind (card or text)".into(),
        )),
        (Some(_), Some(e)) if e.kind == EvidenceKind::Elicited => Err(StoreError::Decode(
            "an elicited approval is the human's own answer: it has no relay".into(),
        )),
        (None, Some(e)) if e.kind != EvidenceKind::Elicited => Err(StoreError::Decode(format!(
            "evidence kind {} needs a relay",
            e.kind.as_str()
        ))),
        _ => Ok(()),
    }
}
