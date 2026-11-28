//! The core types: blocks, changes, proposals, decisions and the project tree.
pub mod actor;
pub mod answer;
pub mod assessment;
pub mod block;
mod canon;
mod change;
pub mod check_request;
mod coord;
pub mod decision;
pub mod did_you_mean;
pub mod dispute;
pub mod encoding;
pub mod engine_fields;
pub mod entity;
pub mod foreign;
mod hash;
mod id;
pub mod key;
pub mod list_parts;
mod order;
pub mod plan;
pub mod plan_encoding;
pub mod redaction;
pub mod repo_id;
pub mod signature;
mod strict;
pub mod tree;
mod value;

pub use answer::{Answer, AnswerAct};
pub use block::{Block, Link, RefMode, RefSpan, Tracking, hash_of, ref_spans};
pub use canon::{
    ActorRun, ApprovalEvidence, Assurance, EvidenceKind, LandingRecord, Proposal, RelayEvidence,
    SnapshotDelta, SnapshotDeltaError, StateSnapshot, Tag, diff_snapshots, fold_snapshot_delta,
    snapshot_map_id, validate_snapshot_delta_form,
};
pub use change::{
    AltChoice, Change, ChangeLinks, ChangeReadIdentity, EditorialClass, Justification, Op,
    PortedFrom, Provenance, Role,
};
pub use coord::{AltMember, AltSet, AltStatus, Intent, IntentStatus};
pub use hash::Hash;
pub use id::{BlockId, CROCKFORD, IdError};
#[doc(hidden)]
pub use id::{ids_seeded_for_tests, seed_ids_for_tests, unseed_ids_for_tests};
pub use order::{
    MAX_ORDER_KEY_LEN, OrderError, order_between, order_run, rebalance_keys, valid_order_key,
};
pub use plan::{
    Plan, PlanAct, PlanAnswer, PlanHead, PlanKind, PlanOutcome, PlanSeal, SealedItem, item_hash,
};
pub use redaction::{
    AssessmentSupport, BlockResidue, CarriedSpan, ChangeResidue, CopyKind, CopyRow, CopyStatus,
    DropSpan, FramePlace, ImpactKind, ImpactRelation, ImpactRow, ReasonClass, RedactTarget,
    RedactedBlockIdentity, Redaction, RedactionApply, RedactionCarried, RedactionManifest,
    RedactionResidue, RedactionWarning, ResidualOp,
};
pub use repo_id::RepoId;
pub use value::{FieldValue, MAX_FIELD_NESTING, field_nesting_fix, field_nesting_message};
pub mod reference;
pub mod review;
pub use review::{Citation, Review, ReviewSubject, Verdict};
pub mod semantic;
pub use semantic::{PairItem, PairSide, PairTarget, SemanticTension, pair_key, pair_key_sides};
