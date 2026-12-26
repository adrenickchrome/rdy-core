use crate::segment::Location;
use rdy_model::{BlockId, Hash, RepoId};
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// An I/O failure. `From<io::Error>` turns a missing payload a read path carried inside an
    /// `io::Error` (`segment::UnauthorizedHole`) into `RedactionCorrupt` instead.
    #[error("i/o error: {0}")]
    Io(#[source] std::io::Error),
    #[error("index error: {0}")]
    Db(String),
    #[error("cannot decode object: {0}")]
    Decode(String),
    /// A write the store's checks refuse (a verdict, a semantic tension version or an inbox
    /// subscription that breaks a rule); nothing was written. Not damage: `Decode` is a stored
    /// object or ref that does not decode.
    #[error("{0}")]
    Refused(String),
    /// A pushed chain that breaks the chain rules (E_BAD_RECORD): the text is
    /// `check_holder::chain_rules`'s. Nothing was written.
    #[error("{0}")]
    ChainRules(String),
    #[error("object {0} not found")]
    NotFound(Hash),
    #[error("store at {0} is locked by another process")]
    Locked(PathBuf),
    /// A sync state write whose compare failed (D-3RSCW): another push or pull with the remote
    /// owns its `upload` or `pending` ref (E_LOCKED). Nothing was written.
    #[error("a push or pull with remote {0} is running")]
    SyncBusy(String),
    /// The store's lock was free but its index is still open: a `StoreReader` (or a state built
    /// on one) of an earlier open in this process outlived its store.
    #[error("store at {0} is still open through a reader of an earlier open in this process")]
    HeldByReader(PathBuf),
    #[error("stale base for {id}: change was based on {expected}, current is {actual:?}")]
    StaleBase {
        id: BlockId,
        expected: Hash,
        actual: Option<Hash>,
    },
    #[error("unknown block {0}")]
    UnknownBlock(BlockId),
    #[error("block {0} already exists")]
    AlreadyExists(BlockId),
    #[error("unknown view {0:?}")]
    UnknownView(String),
    #[error("view {0:?} exists")]
    ViewExists(String),
    #[error("view {0:?} is closed")]
    ViewClosed(String),
    /// The proposal version named is not its stable's latest (`proposal/<stable>`).
    #[error("proposal {stable} moved to version {latest}")]
    ProposalMoved { stable: Hash, latest: Hash },
    /// A proposal version with no changes: it would land as an empty landing, again and again.
    #[error("a proposal of view {0:?} needs at least one change")]
    EmptyProposal(String),
    #[error("conflict on block {id}")]
    Conflict { id: BlockId },
    #[error("block {0} is a frozen decision and cannot change")]
    Frozen(BlockId),
    /// A create of an id canon removed after the base the writer read: the write never saw that
    /// delete, so it does not undo it.
    #[error("block {0} was deleted in canon after the base this write read")]
    DeletedSince(BlockId),
    #[error("acknowledged writes are missing from the log ({}): {detail}", .segment.display())]
    MissingFrames { segment: PathBuf, detail: String },
    /// The store's format is not one this rdy can open (written by a newer rdy, or its FORMAT
    /// file is unreadable).
    #[error("{message}")]
    Format { message: String, fix: String },
    /// An undo that ends a chain of more than `MAX_UNDO_DEPTH` undos of undos: the store is
    /// sound, the walk refuses to follow it.
    #[error("view {view:?}: op {op} ends a chain of more than 64 undos of undos")]
    UndoTooDeep { view: String, op: Hash },
    /// A write that combines moves from different changes (a fork's or a landing's rebase)
    /// would make two blocks each other's ancestors; nothing was written.
    #[error("{message}")]
    ParentCycle { message: String, fix: String },
    /// A file that is not a dump this rdy reads, or a damaged dump: `at` is the byte offset of
    /// the record that failed, `what` says how (`crate::dump`).
    #[error("dump damaged at byte {at}: {what}")]
    Dump { at: u64, what: String },
    /// The object's content was removed by redaction `request` (E_REDACTED): a raw read of its
    /// payload, a blob with a removed chunk, or a write that would bring an erased hash back.
    #[error("Content removed by redaction {request}.")]
    Redacted { request: Hash },
    /// A reader captured a redaction epoch older than the store's (E_REDACTED_STATE).
    #[error("This read state predates content removal.")]
    RedactedState,
    /// A content removal without a person's approval (E_REDACTION_HUMAN).
    #[error("Content removal needs a person's approval.")]
    RedactionHuman,
    /// An authorized removal that has not finished (E_REDACTION_PENDING).
    #[error("Content removal was authorized but has not finished.")]
    RedactionPending,
    /// The spans or sources a request binds changed since it was prepared (E_REDACTION_STALE).
    #[error("The redaction report changed after the request was recorded.")]
    RedactionStale,
    /// A stored or prepared redaction record that does not authorize the payload at this frame
    /// location (E_REDACTION_CORRUPT): stored proof damage names the offending frame, a malformed
    /// preparation names its claimed span.
    #[error("The redaction record does not authorize the missing payload at {segment}:{offset}.")]
    RedactionCorrupt { segment: u32, offset: u64 },
    /// A redaction over one of the fixed bounds (E_REDACTION_LIMIT); `limit` is one of
    /// `crate::redaction::limit::ALL`.
    #[error("The redaction exceeds {limit}.")]
    RedactionLimit { limit: &'static str },
    /// The store's span map (`crate::dedup`) is damaged: a bad header, a damaged interior row,
    /// a forward source, an overlap, a row past the sealed log, or a removal that does not
    /// cover every mapped copy (E_IO).
    #[error("the store span map is damaged")]
    DedupCorrupt,
    /// A span map row over 256 bytes, or a failed allocation of span map work (E_LIMIT).
    #[error("the store span map exceeds its limits")]
    DedupLimit,
    /// A read projection (a stub or a residual change) offered to a writer (E_BAD_INPUT).
    #[error("A read projection cannot be written.")]
    ProjectedWrite,
    /// A write to a store this rdy may only read (E_STORE_READ_ONLY): `feature` is the store's
    /// first unknown read-only feature by name, and `required_rdy` the build it names.
    #[error("store feature {feature} permits reads only")]
    ReadOnly {
        feature: String,
        required_rdy: String,
    },
    /// A write through a store opened as a port's source (E_STORE_READ_ONLY,
    /// `Store::open_source_read_only`).
    #[error("this store was opened as a read-only port source")]
    PortSource,
    /// A read-only open of a store with no lock file (E_STORE_READ_ONLY): the open never
    /// creates one in the source store.
    #[error("the read-only store has no lock file")]
    ReadOnlyNoLock,
    /// A normal open of, or a write to, a follower of the source `0` (E_STORE_FOLLOWER).
    #[error("this store is a read-only follower of {0}")]
    Follower(RepoId),
    /// A follower mark that is missing, damaged or does not fit its log (E_DUMP_CHAIN).
    #[error("{0}")]
    FollowerMark(FollowerMarkFailure),
    /// The walk that checks a follower mark against its log passed its frame bound (E_LIMIT).
    #[error("the follower mark check exceeds 100000000 frames")]
    FollowerMarkCheckLimit,
    /// A store that needs an upgrade (planned steps, or a sealed upgrade not yet completed),
    /// opened under a policy that does not upgrade it, or written before its completion
    /// (E_STORE_FORMAT).
    #[error("the store needs an upgrade before it can open")]
    UpgradeRequired,
    /// A store upgrade that failed (`crate::upgrade`); `backup` is the backup it kept, if any,
    /// and `detail` the failed check's own error text, if any.
    #[error("{}", upgrade_message(*failure, backup.as_deref(), detail.as_deref()))]
    Upgrade {
        failure: UpgradeFailure,
        backup: Option<PathBuf>,
        detail: Option<String>,
    },
}

/// Why a store's follower mark does not hold (`crate::follower`; closed). Each `Display` is the
/// whole message of its `E_DUMP_CHAIN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FollowerMarkFailure {
    #[error("the follower mark is not a private regular file")]
    NotPrivate,
    #[error("the follower mark exceeds 262144 bytes")]
    TooLarge,
    #[error("the follower mark cannot be read")]
    Unreadable,
    #[error("the follower mark does not start with \"rdy follower 1\"")]
    BadHeader,
    #[error("the follower mark is not valid JSON")]
    BadJson,
    #[error("the follower mark has an unknown field")]
    UnknownField,
    #[error("the follower mark has an invalid project file list")]
    BadFiles,
    #[error("the follower mark names repo {mark}, but the log holds repo {log}")]
    Repo { mark: RepoId, log: RepoId },
    #[error(
        "the follower mark ends at {}.{}, past the log's end at {}.{}",
        .mark.segment, .mark.offset, .log.segment, .log.offset
    )]
    PastEnd { mark: Location, log: Location },
    #[error("the follower mark's batch marker differs from the log's at its saved end")]
    Marker,
    #[error("the follower mark's store format differs from the log's at its saved end")]
    StoreFormat,
    /// An explicit follower open of a store with no mark.
    #[error("this store has no follower mark")]
    Missing,
}

/// Why a store upgrade failed (`crate::upgrade`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeFailure {
    /// The store changed after the upgrade was planned (E_UPGRADE_MOVED).
    Moved,
    /// The backup is incomplete or does not match the store (E_UPGRADE_BACKUP).
    BackupMismatch,
    /// The store holds a link or a special file, which no backup copies (E_UPGRADE_BACKUP).
    BackupFileType,
    /// The upgrade batch is durable, but the store check failed (E_UPGRADE_FAILED).
    CheckFailed,
    /// The upgrade batch is durable, but the engine's full fsck failed (E_UPGRADE_FAILED).
    FsckFailed,
    /// The backup would pass its file count or path length bound (E_LIMIT).
    Limit,
}

impl UpgradeFailure {
    /// The failure's message, without the backup.
    pub fn message(self) -> &'static str {
        match self {
            UpgradeFailure::Moved => "the store changed after the upgrade was planned",
            UpgradeFailure::BackupMismatch => {
                "the upgrade backup is incomplete or does not match the store"
            }
            UpgradeFailure::BackupFileType => "the store contains a link or a special file",
            UpgradeFailure::CheckFailed | UpgradeFailure::FsckFailed => {
                "the upgrade batch is durable, but the store check failed"
            }
            UpgradeFailure::Limit => "the upgrade backup exceeds its file or path limit",
        }
    }

    /// The failure's fix.
    pub fn fix(self) -> &'static str {
        match self {
            UpgradeFailure::Moved => {
                "run rdy_upgrade with dry_run true, or rdy upgrade --dry-run, then retry"
            }
            UpgradeFailure::BackupMismatch => "move the incomplete backup aside, then retry",
            UpgradeFailure::BackupFileType => {
                "remove the link or special file, then retry the upgrade"
            }
            UpgradeFailure::CheckFailed | UpgradeFailure::FsckFailed => {
                "stop the daemon and restore the backup before retrying"
            }
            UpgradeFailure::Limit => "reduce the store's extra files, then retry",
        }
    }
}

/// The most bytes of a failed check's own error text that an upgrade failure's message holds
/// ([`upgrade_message`]); fsck gives the whole text.
pub const MAX_UPGRADE_DETAIL: usize = 4096;

/// What an upgrade failure's message says after a check's text that it cut.
pub const UPGRADE_DETAIL_CUT: &str = " ... (cut; run rdy fsck for the full list)";

/// The message of an upgrade failure: the failure's text, then `: {detail}` when the failed
/// check gave its own error text, then `; backup: {name}` when a backup was kept, where
/// `{name}` is the backup's file name (the receipt's `backup`), never a path. A detail longer
/// than [`MAX_UPGRADE_DETAIL`] bytes is cut at a character boundary at or before that length,
/// and [`UPGRADE_DETAIL_CUT`] follows it.
pub fn upgrade_message(
    failure: UpgradeFailure,
    backup: Option<&std::path::Path>,
    detail: Option<&str>,
) -> String {
    let mut out = failure.message().to_string();
    if let Some(d) = detail {
        out.push_str(": ");
        if d.len() > MAX_UPGRADE_DETAIL {
            let mut end = MAX_UPGRADE_DETAIL;
            while !d.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&d[..end]);
            out.push_str(UPGRADE_DETAIL_CUT);
        } else {
            out.push_str(d);
        }
    }
    if let Some(name) = backup.and_then(|b| b.file_name()) {
        out.push_str("; backup: ");
        out.push_str(&name.to_string_lossy());
    }
    out
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> StoreError {
        if let Some(crate::segment::UnauthorizedHole(at)) = e
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<crate::segment::UnauthorizedHole>())
        {
            return StoreError::corrupt_at(*at);
        }
        StoreError::Io(e)
    }
}

impl StoreError {
    /// The corrupt-span refusal at frame location `at`.
    pub(crate) fn corrupt_at(at: crate::segment::Location) -> StoreError {
        StoreError::RedactionCorrupt {
            segment: at.segment,
            offset: at.offset,
        }
    }
}

pub(crate) fn db<E: std::fmt::Display>(e: E) -> StoreError {
    StoreError::Db(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A check's text longer than the cap is cut at a character boundary, with the note to run
    /// fsck; a short one stands whole.
    #[test]
    fn an_upgrade_message_caps_the_check_detail() {
        let backup = std::path::Path::new("/x/store.backup");
        // a two-byte character across the cap
        let long = format!(
            "{}é{}",
            "a".repeat(MAX_UPGRADE_DETAIL - 1),
            "b".repeat(70_000)
        );
        let m = upgrade_message(UpgradeFailure::CheckFailed, Some(backup), Some(&long));
        let head = format!("{}: ", UpgradeFailure::CheckFailed.message());
        let tail = "; backup: store.backup";
        assert!(m.starts_with(&head), "{m}");
        assert!(m.ends_with(&format!("{UPGRADE_DETAIL_CUT}{tail}")), "{m}");
        let kept = &m[head.len()..m.len() - UPGRADE_DETAIL_CUT.len() - tail.len()];
        assert_eq!(kept, "a".repeat(MAX_UPGRADE_DETAIL - 1));
        let short = upgrade_message(UpgradeFailure::CheckFailed, None, Some("plan x: bad"));
        assert_eq!(
            short,
            format!("{}: plan x: bad", UpgradeFailure::CheckFailed.message())
        );
        let exact = "c".repeat(MAX_UPGRADE_DETAIL);
        let m = upgrade_message(UpgradeFailure::CheckFailed, None, Some(&exact));
        assert!(
            m.ends_with(&exact) && !m.contains(UPGRADE_DETAIL_CUT),
            "{m}"
        );
    }
}
