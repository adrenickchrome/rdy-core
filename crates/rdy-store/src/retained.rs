//! An upper bound on the heap storage a decoded record owns, by its own types: what the record
//! cache of one open (`crate::stream_source`) charges a kept decoded value.
//!
//! [`Retained::owned`] is the bytes a value's own allocations hold beyond its inline size. Each
//! type says what it owns from its real types and capacities, never from a serialized form:
//! a `String` or `Vec` its capacity times its element's size, a `BTreeMap` its B-tree
//! nodes at their full size, each with [`ALLOCATION`] for the allocator's header and
//! rounding, and then what each element owns in turn. Struct impls destructure every field, so
//! a field added to a model type fails to compile here until it is counted.
//!
//! [`value_owned`] bounds the records of the kinds whose types have an impl here. A record of
//! any other kind (a redaction, a redaction residue, a review) has no bound, and the cache keeps
//! no value of it: its consumers decode it as they did with no cache.
use crate::decoded_record::DecodedRecord;
use crate::plan_record::PlanRecord;
use rdy_model::assessment::PolicyRef;
use rdy_model::check_request::{CheckCode, CheckMode, CheckRequest, CheckSubject};
use rdy_model::dispute::{Dispute, DisputeOutcome, DisputeResolution};
use rdy_model::encoding::EncodedIdentity;
use rdy_model::foreign::{ForeignId, ForeignLink, ForeignParts, ForeignPin};
use rdy_model::plan_encoding::PlanDeltaV1;
use rdy_model::redaction::{RedactedBlockIdentity, RedactionApply};
use rdy_model::signature::Signature;
use rdy_model::{
    ActorRun, AltChoice, Answer, AnswerAct, ApprovalEvidence, Assurance, Block, BlockId, Change,
    ChangeLinks, ChangeReadIdentity, EditorialClass, EvidenceKind, FieldValue, Hash, Justification,
    LandingRecord, Link, Op, Plan, PlanAct, PlanAnswer, PlanHead, PlanKind, PlanOutcome, PlanSeal,
    PortedFrom, Provenance, RelayEvidence, RepoId, Role, SealedItem, SnapshotDelta, Tag,
};
use std::collections::BTreeMap;
use std::mem::{align_of, size_of};

/// The bytes charged for one heap allocation beyond what it asks for: the allocator's header
/// and its rounding up to a size class.
pub(crate) const ALLOCATION: usize = 16;

/// The entries of one node of std's `BTreeMap` (`CAPACITY = 2 * B - 1`, `B = 6`).
const NODE_ENTRIES: usize = 11;

/// The fewest entries a node other than the root holds (std's `MIN_LEN = B - 1`): an insert
/// splits a node only when it is full, into two of at least this many, and a decoded value is
/// built by inserts alone.
const NODE_MIN_ENTRIES: usize = 5;

/// The bytes one B-tree node of `K` keys and `V` values may hold, charged as an internal node
/// (the larger kind) whatever its height: its parent link, index and length; its keys and
/// values; padding before each array and at its end; its edges; and its allocation.
fn node_bytes<K, V>() -> usize {
    let align = align_of::<usize>()
        .max(align_of::<K>())
        .max(align_of::<V>());
    let header = size_of::<usize>() + 2 * size_of::<u16>();
    let data = header + NODE_ENTRIES * (size_of::<K>() + size_of::<V>()) + 3 * align;
    data + (NODE_ENTRIES + 1) * size_of::<usize>() + ALLOCATION
}

/// The most nodes a B-tree of `len` entries holds: none when empty, else the root and the other
/// nodes, each of which holds at least [`NODE_MIN_ENTRIES`] of the entries the root leaves.
fn node_count(len: usize) -> usize {
    if len == 0 {
        0
    } else {
        1 + (len - 1).div_ceil(NODE_MIN_ENTRIES)
    }
}

/// The heap storage a value owns beyond its inline size, as an upper bound in bytes.
pub(crate) trait Retained {
    fn owned(&self) -> usize;
}

/// Types that own no heap storage. Each must be `Copy`, which a type that owns an allocation
/// cannot be, so the claim is checked when this compiles.
macro_rules! no_storage {
    ($($t:ty),* $(,)?) => {
        $(
            impl Retained for $t {
                fn owned(&self) -> usize {
                    const fn copy<T: Copy>() {}
                    copy::<$t>();
                    0
                }
            }
        )*
    };
}

no_storage!(
    bool,
    u16,
    i64,
    Hash,
    RepoId,
    Role,
    EditorialClass,
    PortedFrom,
    Assurance,
    EvidenceKind,
    AnswerAct,
    EncodedIdentity,
    ChangeReadIdentity,
    DisputeOutcome,
    CheckMode,
    PlanAct,
    PlanKind,
    PlanOutcome,
);

fn sum<'a, T: Retained + 'a>(items: impl IntoIterator<Item = &'a T>) -> usize {
    items
        .into_iter()
        .fold(0usize, |n, v| n.saturating_add(v.owned()))
}

impl Retained for String {
    fn owned(&self) -> usize {
        match self.capacity() {
            0 => 0,
            n => n.saturating_add(ALLOCATION),
        }
    }
}

impl<T: Retained> Retained for Vec<T> {
    fn owned(&self) -> usize {
        let buffer = match self.capacity().saturating_mul(size_of::<T>()) {
            0 => 0,
            n => n.saturating_add(ALLOCATION),
        };
        buffer.saturating_add(sum(self))
    }
}

impl<T: Retained> Retained for Option<T> {
    fn owned(&self) -> usize {
        self.as_ref().map_or(0, T::owned)
    }
}

impl<A: Retained, B: Retained> Retained for (A, B) {
    fn owned(&self) -> usize {
        self.0.owned().saturating_add(self.1.owned())
    }
}

impl<K: Retained, V: Retained> Retained for BTreeMap<K, V> {
    fn owned(&self) -> usize {
        node_count(self.len())
            .saturating_mul(node_bytes::<K, V>())
            .saturating_add(sum(self.keys()))
            .saturating_add(sum(self.values()))
    }
}

impl Retained for BlockId {
    /// Its text: a decoded id is built by `BlockId::parse`, which copies the text into a buffer
    /// of exactly its length.
    fn owned(&self) -> usize {
        match self.as_str().len() {
            0 => 0,
            n => n.saturating_add(ALLOCATION),
        }
    }
}

impl Retained for FieldValue {
    fn owned(&self) -> usize {
        match self {
            FieldValue::Null | FieldValue::Bool(_) | FieldValue::Int(_) => 0,
            FieldValue::Str(s) => s.owned(),
            FieldValue::List(v) => v.owned(),
            FieldValue::Map(m) => m.owned(),
        }
    }
}

impl Retained for Provenance {
    fn owned(&self) -> usize {
        let Provenance {
            actor,
            run,
            role,
            at_ms,
        } = self;
        actor.owned() + run.owned() + role.owned() + at_ms.owned()
    }
}

impl Retained for ActorRun {
    fn owned(&self) -> usize {
        let ActorRun { actor, run } = self;
        actor.owned() + run.owned()
    }
}

impl Retained for AltChoice {
    fn owned(&self) -> usize {
        let AltChoice { set, member } = self;
        set.owned() + member.owned()
    }
}

impl Retained for RelayEvidence {
    fn owned(&self) -> usize {
        let RelayEvidence {
            quoted,
            session_ref,
            question,
        } = self;
        quoted.owned() + session_ref.owned() + question.owned()
    }
}

impl Retained for ApprovalEvidence {
    fn owned(&self) -> usize {
        let ApprovalEvidence {
            kind,
            options,
            choice,
            card_hash,
        } = self;
        kind.owned() + options.owned() + choice.owned() + card_hash.owned()
    }
}

impl Retained for PolicyRef {
    fn owned(&self) -> usize {
        let PolicyRef { block, version } = self;
        block.owned() + version.owned()
    }
}

impl Retained for Link {
    fn owned(&self) -> usize {
        let Link { target, part } = self;
        target.owned() + part.owned()
    }
}

impl Retained for ForeignId {
    fn owned(&self) -> usize {
        let ForeignId { repo, id } = self;
        repo.owned() + id.owned()
    }
}

impl Retained for ForeignLink {
    fn owned(&self) -> usize {
        let ForeignLink { target, part } = self;
        target.owned() + part.owned()
    }
}

impl Retained for ForeignPin {
    fn owned(&self) -> usize {
        let ForeignPin { content, encoding } = self;
        content.owned() + encoding.owned()
    }
}

impl Retained for ForeignParts {
    fn owned(&self) -> usize {
        let ForeignParts { links, pins } = self;
        links.owned() + pins.owned()
    }
}

impl Retained for RedactedBlockIdentity {
    fn owned(&self) -> usize {
        let RedactedBlockIdentity {
            version,
            content_hash,
            frozen,
            request,
        } = self;
        version.owned() + content_hash.owned() + frozen.owned() + request.owned()
    }
}

impl Retained for Block {
    fn owned(&self) -> usize {
        let Block {
            id,
            block_type,
            parent,
            order,
            fields,
            body,
            links,
            pins,
            foreign,
            read_identity,
        } = self;
        [
            id.owned(),
            block_type.owned(),
            parent.owned(),
            order.owned(),
            fields.owned(),
            body.owned(),
            links.owned(),
            pins.owned(),
            foreign.owned(),
            read_identity.owned(),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }
}

impl Retained for Op {
    fn owned(&self) -> usize {
        match self {
            Op::Create { block } => block.owned(),
            Op::Update { base, block } => base.owned() + block.owned(),
            Op::Delete { base, id } => base.owned() + id.owned(),
        }
    }
}

impl Retained for Justification {
    fn owned(&self) -> usize {
        match self {
            Justification::Implements(ids) => ids.owned(),
            Justification::Editorial { class, reason } => class.owned() + reason.owned(),
            Justification::Reflects { sources, code } => sources.owned() + code.owned(),
        }
    }
}

impl Retained for ChangeLinks {
    fn owned(&self) -> usize {
        let ChangeLinks {
            intent,
            alternative,
            client_nonce,
            imported_by,
            replayed_from,
            briefing,
            ported_from,
        } = self;
        intent.owned()
            + alternative.owned()
            + client_nonce.owned()
            + imported_by.owned()
            + replayed_from.owned()
            + briefing.owned()
            + ported_from.owned()
    }
}

impl Retained for Change {
    fn owned(&self) -> usize {
        let Change {
            view,
            ops,
            deps,
            provenance,
            justification,
            message,
            links,
            read_identity,
        } = self;
        [
            view.owned(),
            ops.owned(),
            deps.owned(),
            provenance.owned(),
            justification.owned(),
            message.owned(),
            links.owned(),
            read_identity.owned(),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }
}

impl Retained for LandingRecord {
    fn owned(&self) -> usize {
        let LandingRecord {
            proposal,
            prev,
            state,
            approved_by,
            changes,
            chosen,
            checks,
            assurance,
            relayed_by,
            relay_evidence,
            approved_version,
            rebased_from,
            evidence,
            assessment,
            policy,
            read_identity,
        } = self;
        [
            proposal.owned(),
            prev.owned(),
            state.owned(),
            approved_by.owned(),
            changes.owned(),
            chosen.owned(),
            checks.owned(),
            assurance.owned(),
            relayed_by.owned(),
            relay_evidence.owned(),
            approved_version.owned(),
            rebased_from.owned(),
            evidence.owned(),
            assessment.owned(),
            policy.owned(),
            read_identity.owned(),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }
}

impl Retained for SnapshotDelta {
    fn owned(&self) -> usize {
        let SnapshotDelta {
            landing,
            base,
            full,
            set,
            drop,
        } = self;
        landing.owned() + base.owned() + full.owned() + set.owned() + drop.owned()
    }
}

impl Retained for Tag {
    fn owned(&self) -> usize {
        let Tag {
            name,
            landing,
            message,
            tagged_by,
        } = self;
        name.owned() + landing.owned() + message.owned() + tagged_by.owned()
    }
}

impl Retained for Answer {
    fn owned(&self) -> usize {
        let Answer {
            item,
            act,
            option,
            label,
            options,
            card_hash,
            targets,
            person,
            relayed_by,
            relay_evidence,
            evidence_kind,
            note,
        } = self;
        [
            item.owned(),
            act.owned(),
            option.owned(),
            label.owned(),
            options.owned(),
            card_hash.owned(),
            targets.owned(),
            person.owned(),
            relayed_by.owned(),
            relay_evidence.owned(),
            evidence_kind.owned(),
            note.owned(),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }
}

/// A byte buffer: its capacity and allocation.
fn bytes_owned(v: &Vec<u8>) -> usize {
    match v.capacity() {
        0 => 0,
        n => n.saturating_add(ALLOCATION),
    }
}

impl Retained for Signature {
    fn owned(&self) -> usize {
        let Signature {
            subject,
            namespace,
            statement,
            sig,
            signed_by,
        } = self;
        subject.owned()
            + namespace.owned()
            + bytes_owned(statement)
            + bytes_owned(sig)
            + signed_by.owned()
    }
}

impl Retained for RedactionApply {
    fn owned(&self) -> usize {
        let RedactionApply {
            request,
            landing,
            report_hash,
        } = self;
        request.owned() + landing.owned() + report_hash.owned()
    }
}

impl Retained for Dispute {
    fn owned(&self) -> usize {
        let Dispute {
            landing,
            opened_by,
            reason,
            at_ms,
        } = self;
        landing.owned() + opened_by.owned() + reason.owned() + at_ms.owned()
    }
}

impl Retained for DisputeResolution {
    fn owned(&self) -> usize {
        let DisputeResolution {
            dispute,
            outcome,
            by,
            correction,
        } = self;
        dispute.owned() + outcome.owned() + by.owned() + correction.owned()
    }
}

impl Retained for CheckCode {
    fn owned(&self) -> usize {
        let CheckCode { repo, from, to } = self;
        repo.owned() + from.owned() + to.owned()
    }
}

impl Retained for CheckSubject {
    fn owned(&self) -> usize {
        let CheckSubject {
            blocks,
            change,
            version,
            code,
        } = self;
        blocks.owned() + change.owned() + version.owned() + code.owned()
    }
}

impl Retained for CheckRequest {
    fn owned(&self) -> usize {
        let CheckRequest {
            check,
            subject,
            scope,
            case_hash,
            mode,
            reason,
            requested_by,
            relayed_by,
            relay,
        } = self;
        [
            check.owned(),
            subject.owned(),
            scope.owned(),
            case_hash.owned(),
            mode.owned(),
            reason.owned(),
            requested_by.owned(),
            relayed_by.owned(),
            relay.owned(),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }
}

impl Retained for PlanAnswer {
    fn owned(&self) -> usize {
        let PlanAnswer {
            item,
            act,
            reason,
            subject,
            cause,
            by,
        } = self;
        item.owned() + act.owned() + reason.owned() + subject.owned() + cause.owned() + by.owned()
    }
}

impl Retained for PlanHead {
    fn owned(&self) -> usize {
        let PlanHead { repo, head } = self;
        repo.owned() + head.owned()
    }
}

impl Retained for SealedItem {
    fn owned(&self) -> usize {
        let SealedItem {
            id,
            kind,
            subject,
            cause,
            edge,
            outcome,
            answer,
        } = self;
        id.owned()
            + kind.owned()
            + subject.owned()
            + cause.owned()
            + edge.owned()
            + outcome.owned()
            + answer.owned()
    }
}

impl Retained for PlanSeal {
    fn owned(&self) -> usize {
        let PlanSeal {
            landing,
            version,
            decisions,
            items,
        } = self;
        landing.owned() + version.owned() + decisions.owned() + items.owned()
    }
}

impl Retained for Plan {
    fn owned(&self) -> usize {
        let Plan {
            stable,
            prev,
            view,
            proposal,
            answers,
            heads,
            provenance,
            seal,
            read_identity,
        } = self;
        [
            stable.owned(),
            prev.owned(),
            view.owned(),
            proposal.owned(),
            answers.owned(),
            heads.owned(),
            provenance.owned(),
            seal.owned(),
            read_identity.owned(),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }
}

impl Retained for PlanDeltaV1 {
    fn owned(&self) -> usize {
        let PlanDeltaV1 {
            stable,
            prev,
            view,
            proposal,
            answers_set,
            answers_remove,
            heads,
            provenance,
            seal,
        } = self;
        [
            stable.owned(),
            prev.owned(),
            view.owned(),
            proposal.owned(),
            answers_set.owned(),
            answers_remove.owned(),
            heads.owned(),
            provenance.owned(),
            seal.owned(),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }
}

impl Retained for PlanRecord {
    fn owned(&self) -> usize {
        match self {
            PlanRecord::Full(p) => p.owned(),
            PlanRecord::Delta(d) => d.owned(),
        }
    }
}

/// The bytes a decoded record's boxed value holds: the box's allocation of `T` and what `T`
/// owns.
fn boxed<T: Retained>(v: &T) -> usize {
    (size_of::<T>() + ALLOCATION).saturating_add(v.owned())
}

/// An upper bound on the bytes `d` holds beyond its own inline size, for a record the cache may
/// keep a value of; None for any other record, whose storage has no bound here.
pub(crate) fn value_owned(d: &DecodedRecord) -> Option<usize> {
    Some(match d {
        DecodedRecord::Change(v) => boxed(&**v),
        DecodedRecord::Landing(v) => boxed(&**v),
        DecodedRecord::SnapshotDelta(v) => boxed(&**v),
        DecodedRecord::Tag(v) => boxed(&**v),
        DecodedRecord::Answer(v) => boxed(&**v),
        DecodedRecord::Signature(v) => boxed(&**v),
        DecodedRecord::RedactionApply(v) => boxed(&**v),
        DecodedRecord::Dispute(v) => boxed(&**v),
        DecodedRecord::DisputeResolution(v) => boxed(&**v),
        DecodedRecord::CheckRequest(v) => boxed(&**v),
        DecodedRecord::Plan(v) => boxed(&**v),
        _ => return None,
    })
}
