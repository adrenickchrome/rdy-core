//! The append-only segment log and the derived index.
pub mod answer;
pub mod bounded;
pub mod canon_state;
pub mod carried_records;
mod check;
pub mod check_holder;
mod check_request;
pub mod closure;
pub mod codec;
pub mod compact;
pub mod coord;
pub mod decoded_record;
pub mod dedup;
pub mod dedup_candidates;
pub mod diagram_cache;
mod dispute;
pub mod dump;
pub mod dump_chain;
pub mod dump_scan;
pub mod durable_count;
pub mod error;
pub mod fileid;
pub mod follower;
pub mod foreign;
pub mod foreign_removal;
pub mod fork;
pub mod format;
pub mod fsutil;
pub mod holder;
pub mod hub_canon;
pub mod inbox;
pub mod index;
pub mod ingest;
pub mod kinds;
mod land;
pub mod layout;
pub mod merge;
pub mod meta;
pub mod object_refs;
pub mod overlay_reader;
#[doc(hidden)]
pub mod phase;
pub mod pio;
pub mod plan;
pub mod plan_record;
pub mod publish_unchanged;
pub mod redaction;
pub mod redaction_carried;
pub mod redaction_import;
pub mod redaction_io;
mod retained;
pub mod review;
pub mod root_lock;
pub mod segment;
pub mod signature;
pub mod snapshot;
pub mod snapshot_upgrade;
pub mod start_lock;
mod store;
pub mod stream_error;
pub mod stream_source;
pub mod sync_proof;
pub mod sync_state;
pub mod sync_stream;
pub mod take_batch;
pub mod transition;
pub mod upgrade;
pub mod view;

pub use answer::{ANSWER_REF, PENDING_REF, answer_ref, snooze_ref};
pub use check::{
    REAFFIRM_HOLD_LABEL, REAFFIRM_VIEW_PREFIX, StoreCheck, landing_field_rules,
    landing_reads_proposal_view, local_card_evidence_allowed, reaffirm_view,
};
pub use diagram_cache::{CachedDrawing, DiagramCache};

/// The prefix of the internal view of an adopt card's isolated landing (repo links, D-8VJAZ): the
/// view is `adopt-` and the first 12 hex digits of the card's hash ([`adopt_view`]). No view or
/// run takes a name with this prefix.
pub const ADOPT_VIEW_PREFIX: &str = "adopt-";

/// The label of an adopt card's option that adopts the delivery (`adopt`): the choice the
/// evidence of an adopt answer's landing records.
pub const ADOPT_LABEL: &str = "Adopt the delivery";

/// The internal view of the isolated landing of the adopt card whose hash is `card`.
pub fn adopt_view(card: &rdy_model::Hash) -> String {
    format!("{ADOPT_VIEW_PREFIX}{}", card.short())
}
pub use error::StoreError;
#[doc(hidden)]
pub use index::IndexDump;
pub use land::{
    AltLanding, LandOutcome, LandRequest, PreparedLanding, PreparedReplay, RebasedView, Relay,
    ReplayLanding, ReplayMerge,
};
pub use merge::{
    Conflict, MergeChange, Merged, Side, conflict_id, find_parent_cycle, merge, merge_on_blocks,
};
pub use segment::SegmentReader;
pub use store::OpenPolicy;
pub use store::{
    BlobState, CATCH_UP_CHUNK, CHECKPOINT_FRAMES, CHECKPOINT_IDLE, FrameAt, FrameCheck,
    INDEX_OPEN_SENTINEL, LeftoverHookGuard, MAX_BLOB_BYTES, NoticeCapture, OpenReport, Rollback,
    SealFailure, Store, StoreLock, StoreReader, capture_notices_for_tests, check_chunk_len,
    drop_unclean_for_tests, lock_error, notice, on_leftover_checked_for_tests,
    unclean_closes_for_tests,
};
#[doc(hidden)]
pub use store::{count_frame_reads_for_tests, replay_counts_for_tests, replay_limits_for_tests};
mod state;
pub use state::{
    AdoptProposeRequest, ConflictKind, MergeConflict, OrderOnlyEdits, PinAdoption, PreparedTag,
    ViewRecord, apply_op,
};
pub use view::{Owner, Rechained, ResolvedOp, ViewHead, ViewOp, ViewOpKind, ViewReferrer};
