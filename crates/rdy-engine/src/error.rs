use rdy_schema::Issue;
use rdy_store::StoreError;
use rdy_store::error::UpgradeFailure;
use serde::Serialize;
use std::fmt;

pub const E_LOCKED: &str = "E_LOCKED";
/// The store's lock was free, but an earlier read state of this process still holds its index.
pub const E_HELD_BY_READER: &str = "E_HELD_BY_READER";
/// The fix for [`E_HELD_BY_READER`].
pub const HELD_BY_READER_FIX: &str = "release the earlier read state, then try again";
pub const E_NO_PROJECT: &str = "E_NO_PROJECT";
pub const E_CONFIG: &str = "E_CONFIG";
pub const E_PERMISSION: &str = "E_PERMISSION";
/// A dismissal of a blocking tension by the actor who wrote one of its sides (plan M2d2).
pub const E_SELF_REVIEW: &str = "E_SELF_REVIEW";
/// A review verdict fails its schema (plan M2e1).
pub const E_REVIEW_INVALID: &str = "E_REVIEW_INVALID";
/// A review's case hash is no longer current, or a verdict already settled the request (plan M2e1).
pub const E_REVIEW_STALE: &str = "E_REVIEW_STALE";
/// An agent session wrote into a view another session owns.
pub const E_VIEW_OWNER: &str = "E_VIEW_OWNER";
pub const E_BAD_INPUT: &str = "E_BAD_INPUT";
pub const E_VALIDATION: &str = "E_VALIDATION";
pub const E_UNKNOWN_REF: &str = "E_UNKNOWN_REF";
/// A foreign pin names a version no delivery before the read state holds (repo links).
pub const E_FOREIGN_VERSION: &str = "E_FOREIGN_VERSION";
/// A write changes a cited block or an external decision (repo links, D-8VJAZ).
pub const E_FOREIGN_READ_ONLY: &str = "E_FOREIGN_READ_ONLY";
/// A decision departs from, or an adoption locks, an instruction an organization or team set
/// locks (repo links, D-8VJAZ).
pub const E_INSTRUCTION_LOCKED: &str = "E_INSTRUCTION_LOCKED";
pub const E_UNKNOWN_BLOCK: &str = "E_UNKNOWN_BLOCK";
pub const E_ALREADY_EXISTS: &str = "E_ALREADY_EXISTS";
pub const E_STALE_BASE: &str = "E_STALE_BASE";
pub const E_FROZEN: &str = "E_FROZEN";
pub const E_HAS_CHILDREN: &str = "E_HAS_CHILDREN";
pub const E_NOT_FOUND: &str = "E_NOT_FOUND";
pub const E_IO: &str = "E_IO";
pub const E_RESERVED_VIEW: &str = "E_RESERVED_VIEW";
pub const E_TAG_EXISTS: &str = "E_TAG_EXISTS";
/// A sync stream record is bad (D-D2NPN; `stream_error`).
pub const E_BAD_RECORD: &str = "E_BAD_RECORD";
/// A sync stream record needs an object the stream does not hold.
pub const E_UNRESOLVED_REF: &str = "E_UNRESOLVED_REF";
/// A sync stream's trailer is missing or does not match.
pub const E_STREAM_TRUNCATED: &str = "E_STREAM_TRUNCATED";
/// A sync stream's purpose is not the one asked for.
pub const E_STREAM_PURPOSE: &str = "E_STREAM_PURPOSE";
/// A sync stream or batch belongs to another repo.
pub const E_REPO_MISMATCH: &str = "E_REPO_MISMATCH";
pub const E_BAD_TAG_NAME: &str = "E_BAD_TAG_NAME";
pub const E_VERSION_ORDER: &str = "E_VERSION_ORDER";
pub const E_BAD_NAME: &str = "E_BAD_NAME";
pub const E_PATH_CLASH: &str = "E_PATH_CLASH";
pub const E_FILE_FORMAT: &str = "E_FILE_FORMAT";
pub const E_ALREADY_LANDED: &str = "E_ALREADY_LANDED";
/// No order key fits between two siblings within `MAX_ORDER_KEY_LEN`.
pub const E_ORDER_DEPTH: &str = "E_ORDER_DEPTH";
/// The store was written by a newer rdy, or its FORMAT file is unreadable.
pub const E_STORE_FORMAT: &str = "E_STORE_FORMAT";
/// A tool panicked.
pub const E_INTERNAL: &str = "E_INTERNAL";
/// Input over a hard limit.
pub const E_LIMIT: &str = "E_LIMIT";
/// Two blocks would hold the same key (compared ignoring case).
pub const E_KEY_CLASH: &str = "E_KEY_CLASH";
/// A view of that name exists.
pub const E_VIEW_EXISTS: &str = "E_VIEW_EXISTS";
/// The view is closed: it takes no commit, include, exclude, undo (but the undo of its close)
/// or propose; or an approval, a landing or an advice acceptance names a proposal version that a
/// close of its view withdrew (D-K0SS1).
pub const E_VIEW_CLOSED: &str = "E_VIEW_CLOSED";
/// The proposal version named is not its latest.
pub const E_PROPOSAL_MOVED: &str = "E_PROPOSAL_MOVED";
/// An approval names a version whose exceptions have no confirm answer (F2); `corrected` holds
/// each exception's fresh card.
pub const E_EXCEPTION_OPEN: &str = "E_EXCEPTION_OPEN";
/// A proposal version fails readiness; each reason is an issue with its own code and fix.
pub const E_PROPOSAL_NOT_READY: &str = "E_PROPOSAL_NOT_READY";
/// The authority policy needs a person for the version: `rdy_land` refuses it (D-ZWP7Q).
pub const E_POLICY_HUMAN: &str = "E_POLICY_HUMAN";
/// The version lowers a page's or the corpus's coverage under `coverage.gate: no_lower`: a
/// readiness issue (D-ZWP7Q, D-WB22B, D-T5S9A).
pub const E_COVERAGE_LOWERED: &str = "E_COVERAGE_LOWERED";
/// An answer names a queue item that changed or left the queue since its card was shown;
/// `corrected` holds the fresh card when the item has one.
pub const E_ITEM_MOVED: &str = "E_ITEM_MOVED";
/// The MCP client cannot show rdy's card through form elicitation.
pub const E_ELICITATION_UNAVAILABLE: &str = "E_ELICITATION_UNAVAILABLE";
/// Changes in the view depend on the change being excluded (each one is an issue).
pub const E_HAS_DEPENDENTS: &str = "E_HAS_DEPENDENTS";
/// The project's history is incomplete (a clone took its canon state first) and the call needs
/// records behind its frontier (D-GGTYA).
pub const E_HISTORY_PENDING: &str = "E_HISTORY_PENDING";
/// A read omits history behind an incomplete history's frontier (D-GGTYA).
pub const W_HISTORY_PENDING: &str = "W_HISTORY_PENDING";
/// A change depends on one that is not there (each one is an issue): a subset or an include
/// leaves it out, or a replay or a port needs a parent. It also refuses a proposal, an approval
/// and a landing of changes that build on a change canon holds only as a replay (D-NV9BT).
pub const E_DEPS_MISSING: &str = "E_DEPS_MISSING";
/// The version being landed carries conflicts it has not resolved (each one is an issue).
pub const E_CONFLICT_UNRESOLVED: &str = "E_CONFLICT_UNRESOLVED";
/// The landing would put blocking, undismissed tensions into canon (each one is an issue).
pub const E_BLOCKING_TENSION: &str = "E_BLOCKING_TENSION";
/// An undo would leave the view inconsistent (each blocking op is an issue).
pub const E_UNDO_BLOCKED: &str = "E_UNDO_BLOCKED";
/// An undo would bring back or remove work that has landed.
pub const E_UNDO_LANDING: &str = "E_UNDO_LANDING";
/// The session has no op of its own on the view that can be undone.
pub const E_NOTHING_TO_UNDO: &str = "E_NOTHING_TO_UNDO";
/// A page cursor is unknown, or what it pages (a briefing, a read, a search) moved since its first page.
pub const E_PAGE_STALE: &str = "E_PAGE_STALE";
/// A proposal from a member of an open alternative set names no chosen member (plan M2d1).
pub const E_ALT_UNCHOSEN: &str = "E_ALT_UNCHOSEN";
/// A view is not a member of the alternative set, or a member names another member (plan M2d1).
pub const E_ALT_MEMBER: &str = "E_ALT_MEMBER";
/// A proposal carries a change of a member that lost a chosen alternative set, and records no decision that supersedes or refines the choice (FW-AL1).
pub const E_ALT_CHOSEN: &str = "E_ALT_CHOSEN";
/// A version that chooses in an alternative set names no decision for its considered options: a
/// readiness issue inside `E_VALIDATION` (D-JQD5X).
pub const E_ALT_DECISION: &str = "E_ALT_DECISION";
/// A blocking pack rule fails on stable content: a readiness issue inside `E_VALIDATION`, and a
/// report row of a write's `on_change` that never refuses it (D-JQD5X).
pub const E_RULE_CHECK: &str = "E_RULE_CHECK";
/// An advisory pack rule fails, or a blocking one outside stable content: a warning (D-JQD5X).
pub const W_RULE_CHECK: &str = "W_RULE_CHECK";
/// The intent has expired: it takes no renewal and no withdrawal (plan M2d1).
pub const E_INTENT_EXPIRED: &str = "E_INTENT_EXPIRED";
/// An answer names an item that the change plan in scope does not hold (D-4JMPH, p-EVM5J).
pub const E_PLAN_ITEM: &str = "E_PLAN_ITEM";
/// An approval of a version whose deferral card has no answer yet (D-AAQ9Z).
pub const E_DEFERRAL_OPEN: &str = "E_DEFERRAL_OPEN";
/// A version's change plan has open items on stable content or unanswered tension items
/// (D-ME2HD, D-FQ7AK): a readiness issue, never a refusal of its own.
pub const E_PLAN_OPEN: &str = "E_PLAN_OPEN";
/// The fix of every `E_PAGE_STALE`, for a briefing, read, search, diff and query cursor alike.
pub const PAGE_STALE_FIX: &str =
    "the read, briefing, search, diff or query moved; start again without a cursor";

/// A redaction target that is not a block id, `id@full-version-hash` or `blob:full-manifest-hash`,
/// or that names nothing removable (plan Redaction). Built by [`redaction_target`].
pub const E_REDACTION_TARGET: &str = "E_REDACTION_TARGET";
/// A redaction over one of its fixed bounds. Built by [`redaction_limit`].
pub const E_REDACTION_LIMIT: &str = "E_REDACTION_LIMIT";
/// A redaction without a valid reason class or a reason of 1 to 4096 UTF-8 bytes.
pub const E_REDACTION_REASON: &str = "E_REDACTION_REASON";
/// The report a redaction request binds changed after the request was recorded.
pub const E_REDACTION_STALE: &str = "E_REDACTION_STALE";
/// A content removal without a person's approval: policy and agent-only approval refuse.
pub const E_REDACTION_HUMAN: &str = "E_REDACTION_HUMAN";
/// An authorized content removal that has not finished.
pub const E_REDACTION_PENDING: &str = "E_REDACTION_PENDING";
/// A missing payload that no stored redaction record authorizes.
pub const E_REDACTION_CORRUPT: &str = "E_REDACTION_CORRUPT";
/// A read state taken before a content removal.
pub const E_REDACTED_STATE: &str = "E_REDACTED_STATE";
/// Content a redaction removed.
pub const E_REDACTED: &str = "E_REDACTED";
/// An output budget too small for the redaction warning.
pub const E_REDACTION_BUDGET: &str = "E_REDACTION_BUDGET";

/// The fix of `E_REDACTION_TARGET`.
pub const REDACTION_TARGET_FIX: &str =
    "Use a block id, id@full-version-hash, or blob:full-manifest-hash.";
/// The fix of `E_REDACTION_LIMIT`.
pub const REDACTION_LIMIT_FIX: &str = "Select fewer targets, then run the dry run again.";
/// The fix of `E_REDACTION_LIMIT` when a stopped load's carried record is over its bounds.
pub const STOPPED_LOAD_REDACTION_LIMIT_FIX: &str =
    "Stop at another place, or load the whole chain with no stop.";
/// The fix of `E_REDACTION_LIMIT` when a holder load's removal scan is over its work bounds.
pub const HOLDER_LOAD_REDACTION_LIMIT_FIX: &str =
    "Keep the dump chain and the holder it came from. This rdy cannot load this chain.";
/// The fix of the one `E_REDACTION_LIMIT` row of the error table: it names three cases, the
/// redaction, the stopped load and the holder load. No refusal returns it.
pub const REDACTION_LIMIT_ROW_FIX: &str = "For a redaction, select fewer targets and run the dry run again. For a stopped load, stop at another place, or load the whole chain with no stop. For a holder load, keep the dump chain and the holder it came from; this rdy cannot load it.";
/// The message of `E_REDACTION_REASON`.
pub const REDACTION_REASON_MESSAGE: &str = "The redaction needs a reason and a reason class.";
/// The fix of `E_REDACTION_REASON`.
pub const REDACTION_REASON_FIX: &str =
    "Use secret, personal, legal, or retraction, with a reason of 1 to 4096 UTF-8 bytes.";
/// The fix of `E_REDACTION_STALE`.
pub const REDACTION_STALE_FIX: &str =
    "Record a new request, show its report, and ask for approval again.";
/// The fix of `E_REDACTION_HUMAN`.
pub const REDACTION_HUMAN_FIX: &str =
    "Show the redaction card and relay the person's answer, or approve from the CLI as a human.";
/// The fix of `E_POLICY_HUMAN` (D-ZWP7Q, O14).
pub const POLICY_HUMAN_FIX: &str =
    "show the card to the person and relay their answer: rdy_pending, then rdy_answer";
/// The fix of `E_COVERAGE_LOWERED` (D-ZWP7Q, O17).
pub const COVERAGE_LOWERED_FIX: &str = "see what lowered it with rdy_coverage / rdy coverage, then tie the new content to what it describes";
/// The fix of a follower that cannot open: its bad mark, and its log's `E_REDACTION_CORRUPT`.
pub const FOLLOWER_SEED: &str = "seed a new follower from a full dump of the source store";
/// The fix of `E_REDACTION_PENDING`.
pub const REDACTION_PENDING_FIX: &str =
    "Close the project and reopen it to finish the removal. Do not delete the log.";
/// The fix of `E_REDACTION_CORRUPT`.
pub const REDACTION_CORRUPT_FIX: &str = "Keep the store unchanged and inspect it with rdy fsck.";
/// The fix of `E_REDACTED_STATE`.
pub const REDACTED_STATE_FIX: &str = "Read the project again, or run the dump again.";
/// The fix of `E_REDACTED`.
pub const REDACTED_FIX: &str = "Read the redaction details in the source history.";
/// The message of `E_REDACTION_BUDGET`.
pub const REDACTION_BUDGET_MESSAGE: &str =
    "The output budget is too small for the redaction warning.";
/// The fix of `E_REDACTION_BUDGET`.
pub const REDACTION_BUDGET_FIX: &str =
    "Increase max_tokens, or propose fewer redaction requests at once.";

/// The causes of `E_REDACTION_TARGET`, exactly.
pub const REDACTION_CAUSE_INVALID: &str = "invalid selector";
pub const REDACTION_CAUSE_UNKNOWN: &str = "unknown target";
pub const REDACTION_CAUSE_OTHER_BLOCK: &str = "version belongs to another block";
pub const REDACTION_CAUSE_NOT_BLOB: &str = "target is not a blob manifest";
pub const REDACTION_CAUSE_METADATA: &str = "metadata is not content";

/// The redaction warnings, in their report order; each has an empty fix.
pub const W_REDACTION_COPIES: &str = "W_REDACTION_COPIES";
pub const W_REDACTION_INVENTORY: &str = "W_REDACTION_INVENTORY";
pub const W_REDACTION_QUOTES: &str = "W_REDACTION_QUOTES";
pub const W_REDACTION_REUSE: &str = "W_REDACTION_REUSE";
/// Only with a nonempty quarantine list.
pub const W_REDACTION_QUARANTINE: &str = "W_REDACTION_QUARANTINE";
/// Only for reason class secret.
pub const W_REDACTION_SECRET: &str = "W_REDACTION_SECRET";
pub const W_REDACTION_COPIES_MESSAGE: &str = "This removes bytes from this store. It cannot erase exports, renders, dumps, clones, published files, working copies, backups, or filesystem snapshots.";
pub const W_REDACTION_INVENTORY_MESSAGE: &str = "Dumps, clones, exports, renders, and published versions may hold copies. Their locations are unknown to rdy.";
pub const W_REDACTION_QUOTES_MESSAGE: &str = "Quote matches use complete source strings. Partial quotes may still hold content. Snapshot issue lists and summaries, review citations, tension advice, answer notes and change-plan versions are not erased.";
pub const W_REDACTION_REUSE_MESSAGE: &str = "This store will refuse these object and chunk hashes on later writes. This can block an identical restore or a file that shares a removed chunk.";
pub const W_REDACTION_QUARANTINE_MESSAGE: &str = "Quarantine files may hold the content. Redaction does not remove them. A person can run rdy fsck --clean-quarantine.";
pub const W_REDACTION_SECRET_MESSAGE: &str =
    "Rotate or revoke the secret. Redaction does not undo its exposure.";

/// A local change that holds content a synced removal removed, and that no removal covers
/// (D-FNRXT): it keeps its bytes, and the warning repeats once per change on every read.
pub const W_REDACTION_UNCOVERED: &str = "W_REDACTION_UNCOVERED";
/// The message of `W_REDACTION_UNCOVERED` (D-47HVF `SYNC_UNCOVERED`).
pub const SYNC_UNCOVERED_MESSAGE: &str = "change <change> holds content removed by <removal>";
/// The fix of `W_REDACTION_UNCOVERED`.
pub const SYNC_UNCOVERED_FIX: &str = "redact this content here; a person approves the removal";

/// A public publication profile whose selection references blocks outside it (D-0VCQ5): its
/// output is blocked.
pub const E_PUBLICATION_REFERENCE: &str = "E_PUBLICATION_REFERENCE";
/// A publication baseline that does not verify, does not match the previous publication's
/// record, or comes from outside the candidate's lineage (D-CDQF7).
pub const E_PUBLICATION_BASELINE: &str = "E_PUBLICATION_BASELINE";
/// The message of `E_PUBLICATION_BASELINE` for every reader failure (D-6WD17).
pub const BASELINE_VERIFY_MESSAGE: &str = "The publication baseline does not verify.";
/// The fix of `E_PUBLICATION_BASELINE` for every reader failure.
pub const BASELINE_VERIFY_FIX: &str =
    "Make the baseline again with rdy publication baseline in its source project.";
/// The message of `E_PUBLICATION_BASELINE` when the binding names another publication.
pub const BASELINE_BINDING_MESSAGE: &str =
    "The publication baseline does not match the previous publication <tag> of <repo_id>.";
/// The fix of `E_PUBLICATION_BASELINE` when the binding names another publication.
pub const BASELINE_BINDING_FIX: &str =
    "Make the baseline again from that tag, or pass the record of the publication it came from.";
/// The message of `E_PUBLICATION_BASELINE` for a baseline outside the lineage.
pub const BASELINE_LINEAGE_MESSAGE: &str =
    "The publication baseline comes from a project outside this project's lineage.";
/// The fix of `E_PUBLICATION_BASELINE` for a baseline outside the lineage.
pub const BASELINE_LINEAGE_FIX: &str =
    "Use a baseline from this project or from a project that shares a fork origin with it.";
/// The message of `E_BAD_INPUT` when a baseline make names no tag.
pub const BASELINE_TAG_MESSAGE: &str = "A publication baseline requires a tag.";
/// The fix of `E_BAD_INPUT` when a baseline make names no tag.
pub const BASELINE_TAG_FIX: &str = "Use scope tag:<name>.";
/// A pull cannot re-chain a view: another record names its unpushed work, or a proposal of the
/// view is open (D-4E32E). Canon and the other views still pull.
pub const E_VIEW_DIVERGED: &str = "E_VIEW_DIVERGED";
/// The message of `E_VIEW_EXISTS` when a pull meets a local view of the name with another root
/// (D-47HVF `SYNC_VIEW_EXISTS`).
pub const SYNC_VIEW_EXISTS_MESSAGE: &str = "view <name> has local root <local> and hub root <hub>";
/// The fix of `E_VIEW_EXISTS` when a pull meets a local view with another root.
pub const SYNC_VIEW_EXISTS_FIX: &str = "run rdy pull --take --view <name>";
/// The message of `E_VIEW_EXISTS` when a push names a view whose root is not the hub view's
/// (D-47HVF `SYNC_VIEW_ROOT`).
pub const SYNC_VIEW_ROOT_MESSAGE: &str = "view <name> has local root <local> and hub root <hub>";
/// The fix of `E_VIEW_EXISTS` when a push names a view whose root is not the hub view's.
pub const SYNC_VIEW_ROOT_FIX: &str = "fork the view to another name, then push that view";
/// The message of `E_VIEW_DIVERGED` (D-47HVF `SYNC_VIEW_DIVERGED`). For an open proposal,
/// `<record>` names the proposal.
pub const SYNC_VIEW_DIVERGED_MESSAGE: &str =
    "view <name> cannot re-chain because <record> names its unpushed work";
/// The fix of `E_VIEW_DIVERGED`.
pub const SYNC_VIEW_DIVERGED_FIX: &str =
    "push the view first if the hub head has not moved, or run rdy pull --take --view <name>";
/// The message of `E_BAD_INPUT` when a pushed view forks from a view the hub does not hold
/// (D-47HVF `SYNC_FORK_SOURCE`).
pub const SYNC_FORK_SOURCE_MESSAGE: &str =
    "view <name> forks from view <source>, which the hub does not hold";
/// The fix of `E_BAD_INPUT` when a pushed view forks from a view the hub does not hold.
pub const SYNC_FORK_SOURCE_FIX: &str =
    "push the source view too, or start a view from canon and include the changes";
/// The message of `E_BAD_INPUT` for an undo of an owner change in a view with a hub head
/// (D-47HVF `SYNC_UNDO_OWNER`).
pub const SYNC_UNDO_OWNER_MESSAGE: &str =
    "view <name> has a hub head; undo cannot change its owner";
/// The fix of `E_BAD_INPUT` for an undo of an owner change in a view with a hub head.
pub const SYNC_UNDO_OWNER_FIX: &str = "use rdy view own";
/// The message of `E_BAD_INPUT` when a push or pull names a view twice (D-47HVF
/// `SYNC_VIEW_TWICE`).
pub const SYNC_VIEW_TWICE_MESSAGE: &str = "view <name> is named twice";
/// The fix of `E_BAD_INPUT` when a push or pull names a view twice.
pub const SYNC_VIEW_TWICE_FIX: &str = "name each view once";
/// The message of `E_NOT_FOUND` when a pull names a view the hub lacks (D-47HVF
/// `SYNC_VIEW_MISSING`).
pub const SYNC_VIEW_MISSING_MESSAGE: &str = "view <name> is not on remote <remote>";
/// The fix of `E_NOT_FOUND` when a pull names a view the hub lacks.
pub const SYNC_VIEW_MISSING_FIX: &str =
    "check the name, or push the view from a machine that has it";
/// A push whose local canon does not hold the hub tip (D-47HVF, D-0SC9C): the client's own
/// refusal, checked before any known or put step.
pub const E_DIVERGED: &str = "E_DIVERGED";
/// The message of `E_DIVERGED` (D-47HVF `SYNC_DIVERGED`).
pub const SYNC_DIVERGED_MESSAGE: &str = "local canon does not hold hub tip <tip>";
/// The fix of `E_DIVERGED`.
pub const SYNC_DIVERGED_FIX: &str = "run rdy pull to replay local landings, then push again";
/// The message of `E_BAD_INPUT` when a push or pull names a remote whose mode is not share
/// (D-47HVF `SYNC_REMOTE_MODE`).
pub const SYNC_REMOTE_MODE_MESSAGE: &str = "remote <name> is not a share remote";
/// The fix of `E_BAD_INPUT` when a push or pull names a remote whose mode is not share.
pub const SYNC_REMOTE_MODE_FIX: &str = "set its mode to share, or choose a share remote";
/// The message of `E_STORE_FORMAT` when the hub repo's `min_rdy` is above this rdy (D-4XHPH).
pub const SYNC_MIN_RDY_MESSAGE: &str = "hub repo <name> needs rdy <version>";
/// The fix of `E_STORE_FORMAT` when the hub repo's `min_rdy` is above this rdy.
pub const SYNC_MIN_RDY_FIX: &str = "update rdy to <version> or later";
/// The message of `E_STORE_FORMAT` when a push needs a store feature that the hub's core does
/// not know (D-NS20R).
pub const HUB_FLOOR_MESSAGE: &str = "hub repo <name> runs rdy <hub rdy>, which does not know store feature <feature> (rdy <required_rdy>)";
/// The fix of `HUB_FLOOR_MESSAGE`.
pub const HUB_FLOOR_FIX: &str =
    "ask the hub's owner to upgrade the hub; your work stays in the local project";
/// A write whose new records need a store feature that a hub remote's recorded floor does not
/// know and no older encoding holds (D-NS20R "Feature kinds"): a warning; the write runs.
pub const W_HUB_FLOOR: &str = "W_HUB_FLOOR";
/// The message of `W_HUB_FLOOR`.
pub const HUB_FLOOR_WRITE_MESSAGE: &str = "hub remote <remote> runs rdy <hub rdy>, which does not know store feature <feature>; a push of this work to it will stop until the hub is upgraded";
/// The message of `E_BAD_INPUT` when a URL clone meets a hub repo with no canon (D-D5J18).
pub const CLONE_NO_CANON_MESSAGE: &str = "hub repo <url> has no canon to clone";
/// The fix of `CLONE_NO_CANON_MESSAGE`.
pub const CLONE_NO_CANON_FIX: &str =
    "make the project with rdy init, add this hub repo as a share remote, then push";
/// The message of `E_BAD_INPUT` when a clone from a hub URL asks for a fork (D-47HVF).
pub const CLONE_URL_FORK_MESSAGE: &str =
    "a fork starts from a project or a dump, not from a hub URL";
/// The fix of `CLONE_URL_FORK_MESSAGE`.
pub const CLONE_URL_FORK_FIX: &str =
    "clone the hub repo, then run rdy clone --fork <that project> <dir>";
/// The message of `E_BAD_INPUT` when a clone names both a hub URL and a dump file (D-47HVF).
pub const CLONE_URL_FILE_MESSAGE: &str = "file is not used by clone with url";
/// The fix of `CLONE_URL_FILE_MESSAGE`.
pub const CLONE_URL_FILE_FIX: &str = "remove file or url";
/// The message of `E_BAD_INPUT` when a clone names a tag but is no fork (D-99CWC).
pub const CLONE_AT_NEEDS_FORK_MESSAGE: &str = "a clone keeps the whole history; --at needs --fork";
/// The fix of `CLONE_AT_NEEDS_FORK_MESSAGE`.
pub const CLONE_AT_NEEDS_FORK_FIX: &str = "add --fork, or remove --at";
/// The message of `E_BAD_INPUT` when a fork at a tag names a dump file (D-99CWC).
pub const CLONE_AT_NEEDS_PROJECT_MESSAGE: &str = "--at needs a project";
/// The fix of `CLONE_AT_NEEDS_PROJECT_MESSAGE`.
pub const CLONE_AT_NEEDS_PROJECT_FIX: &str = "load the dump, then fork the loaded project";
/// The fix of `E_ALREADY_EXISTS` when a fork at a tag meets a destination that is not empty.
/// The message is `<dir> is not empty`.
pub const FORK_DESTINATION_FIX: &str = "fork into a new directory, or an empty one";
/// The message of `E_BAD_INPUT` when a member of a hub repo's settings, captured by rdy
/// `<captured>`, does not fit this rdy (D-7PYYS). `<member>` is `pack` or a setting's name.
pub const CLONE_SETTING_MESSAGE: &str =
    "the <member> of hub repo <url> comes from rdy <captured> and does not fit rdy <this>";
/// The fix of `CLONE_SETTING_MESSAGE` when `<captured>` is newer than this rdy.
pub const CLONE_SETTING_NEWER_FIX: &str = "update rdy to <captured> or later, then clone again";
/// The fix of `CLONE_SETTING_MESSAGE` when `<captured>` is this rdy or older.
pub const CLONE_SETTING_OLDER_FIX: &str =
    "have the hub repo's next push come from rdy <this>, then clone again";
/// The message of `E_BAD_INPUT` when a member of a hub repo's settings, with no capturing rdy,
/// does not fit this rdy (D-7PYYS).
pub const CLONE_SETTING_UNNAMED_MESSAGE: &str =
    "the <member> of hub repo <url> does not fit rdy <this>";
/// The fix of `CLONE_SETTING_UNNAMED_MESSAGE`.
pub const CLONE_SETTING_UNNAMED_FIX: &str =
    "update rdy, or have the hub repo's next push come from rdy <this>";
/// The message of `E_UPSTREAM_UNCERTAIN` when a sync write of push `<push>` has no reply
/// (D-H0BZN "Uncertain text").
pub const SYNC_UNCERTAIN_MESSAGE: &str = "the sync write of push <push> may have completed";
/// The fix of `SYNC_UNCERTAIN_MESSAGE`.
pub const SYNC_UNCERTAIN_FIX: &str =
    "run rdy push or rdy pull again: rdy finds the outcome of push <push> before it writes again";
/// An org publication profile whose selection references blocks outside it (D-0VCQ5): a warning
/// on its output.
pub const W_PUBLICATION_REFERENCE: &str = "W_PUBLICATION_REFERENCE";
/// A content block's as-built override disagrees with the status its decisions derive
/// (D-WJ0SJ, D-YAY1G): a warning on writes and source reads.
pub const W_AS_BUILT_OVERRIDE: &str = "W_AS_BUILT_OVERRIDE";

/// `E_REDACTION_TARGET` for `target` (its normalized spelling, or `[]` for no targets) and one of
/// the `REDACTION_CAUSE_*` texts.
pub fn redaction_target(target: &str, cause: &str) -> RdyError {
    RdyError::new(
        E_REDACTION_TARGET,
        format!("Cannot redact {target}: {cause}."),
        REDACTION_TARGET_FIX,
    )
}

/// `E_REDACTION_LIMIT` for one of `rdy_store::redaction::limit::ALL`.
pub fn redaction_limit(limit: &str) -> RdyError {
    RdyError::new(
        E_REDACTION_LIMIT,
        format!("The redaction exceeds {limit}."),
        REDACTION_LIMIT_FIX,
    )
}

/// `E_REDACTION_LIMIT` for `limit` when a stopped load's carried record is over its bounds: the
/// message of [`redaction_limit`], with the stopped load's fix.
pub(crate) fn stopped_load_redaction_limit(limit: &str) -> RdyError {
    let mut e = redaction_limit(limit);
    e.fix = STOPPED_LOAD_REDACTION_LIMIT_FIX.to_string();
    e
}

/// `E_REDACTION_LIMIT` for `limit` when a holder load's removal scan is over its work bounds
/// (scanned frames or bytes): the message names the dump chain, not a redaction, and carries the
/// holder load's fix.
pub(crate) fn holder_load_redaction_limit(limit: &str) -> RdyError {
    RdyError::new(
        E_REDACTION_LIMIT,
        format!("The dump chain exceeds {limit}."),
        HOLDER_LOAD_REDACTION_LIMIT_FIX,
    )
}

/// `E_REDACTION_REASON`.
pub fn redaction_reason() -> RdyError {
    RdyError::new(
        E_REDACTION_REASON,
        REDACTION_REASON_MESSAGE,
        REDACTION_REASON_FIX,
    )
}

/// `E_REDACTION_BUDGET`.
pub fn redaction_budget() -> RdyError {
    RdyError::new(
        E_REDACTION_BUDGET,
        REDACTION_BUDGET_MESSAGE,
        REDACTION_BUDGET_FIX,
    )
}

/// A signing act with no configured key: `signing.key` (a person) or `signing.agent_key` (an
/// agent) is unset. Built by [`signing_key_missing`].
pub const E_SIGNING_KEY_MISSING: &str = "E_SIGNING_KEY_MISSING";
/// A signing key of a type other than `ssh-ed25519` and `sk-ssh-ed25519@openssh.com`. Built by
/// [`signing_key_type`].
pub const E_SIGNING_KEY_TYPE: &str = "E_SIGNING_KEY_TYPE";
/// The caller's SSH agent could not sign; the cause is one of [`NoAgentCause`]. Built by
/// [`no_agent`].
pub const E_NO_AGENT: &str = "E_NO_AGENT";
/// A stored signature that is malformed or fails its cryptographic check. Built by
/// [`sig_invalid`].
pub const E_SIG_INVALID: &str = "E_SIG_INVALID";
/// A valid signature whose statement does not match its subject. Built by
/// [`sig_object_mismatch`].
pub const E_SIG_OBJECT_MISMATCH: &str = "E_SIG_OBJECT_MISMATCH";
/// A valid signature by a key that the allowed-signers file does not trust for its principal and
/// namespace. Built by [`sig_unknown_key`].
pub const W_SIG_UNKNOWN_KEY: &str = "W_SIG_UNKNOWN_KEY";
/// An act saved without its automatic signatures. Built by [`signing_failed`].
pub const W_SIGNING_FAILED: &str = "W_SIGNING_FAILED";

/// The fix of `E_SIGNING_KEY_TYPE`.
pub const SIGNING_KEY_TYPE_FIX: &str = "set an ssh-ed25519 or sk-ssh-ed25519@openssh.com key";
/// The fix of `E_NO_AGENT`.
pub const NO_AGENT_FIX: &str = "check SSH_AUTH_SOCK and the configured key, then try again";
/// The fix of `E_SIG_INVALID`.
pub const SIG_INVALID_FIX: &str = "check the source of this signature; it may be damaged or forged";
/// The fix of `E_SIG_OBJECT_MISMATCH`.
pub const SIG_OBJECT_MISMATCH_FIX: &str = "run rdy sign for this subject, or refuse the record";
/// The fix of `W_SIG_UNKNOWN_KEY`.
pub const SIG_UNKNOWN_KEY_FIX: &str = "add the key and principal to signing.allowed_signers";
/// The fix of `W_SIGNING_FAILED`.
pub const SIGNING_FAILED_FIX: &str = "fix the signing error, then run rdy sign";
/// The fix of the signing `E_LIMIT` ([`signing_limit`]).
pub const SIGNING_LIMIT_FIX: &str = "reduce the input to the stated limit";

/// Why the caller's SSH agent could not sign: the closed list of `E_NO_AGENT` causes. Every
/// surface reports one of these texts and never an agent's own comment, path or error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoAgentCause {
    /// The calling process has no `SSH_AUTH_SOCK`.
    Unset,
    /// The agent socket could not be reached, or it closed before a whole reply.
    ConnectionFailed,
    /// The agent holds no identity for the selected key.
    NotHeld,
    /// The agent answered with a failure (reply type 5, 30 or 102).
    Refused,
    /// The agent's reply is malformed, of the wrong type, or over a decoded bound.
    InvalidReply,
    /// The agent's reply packet is over 262144 bytes.
    ReplyTooLarge,
    /// The caller cancelled the request.
    Cancelled,
    /// The local approver UI has no agent socket: it never asks an agent.
    UiUnavailable,
}

impl NoAgentCause {
    /// Every cause, in the order the error table lists them.
    pub const ALL: [NoAgentCause; 8] = [
        NoAgentCause::Unset,
        NoAgentCause::ConnectionFailed,
        NoAgentCause::NotHeld,
        NoAgentCause::Refused,
        NoAgentCause::InvalidReply,
        NoAgentCause::ReplyTooLarge,
        NoAgentCause::Cancelled,
        NoAgentCause::UiUnavailable,
    ];

    /// The exact cause text.
    pub fn as_str(self) -> &'static str {
        match self {
            NoAgentCause::Unset => "SSH_AUTH_SOCK is not set",
            NoAgentCause::ConnectionFailed => "connection failed",
            NoAgentCause::NotHeld => "key is not held",
            NoAgentCause::Refused => "request refused",
            NoAgentCause::InvalidReply => "invalid reply",
            NoAgentCause::ReplyTooLarge => "reply exceeds 262144 bytes",
            NoAgentCause::Cancelled => "request cancelled",
            NoAgentCause::UiUnavailable => "the local UI has no agent socket",
        }
    }

    /// The cause whose exact text is `text`; `None` for any other text.
    pub fn parse(text: &str) -> Option<NoAgentCause> {
        NoAgentCause::ALL.into_iter().find(|c| c.as_str() == text)
    }
}

impl fmt::Display for NoAgentCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `E_SIGNING_KEY_MISSING` for `setting`: exactly `signing.key` or `signing.agent_key`.
pub fn signing_key_missing(setting: &str) -> RdyError {
    RdyError::new(
        E_SIGNING_KEY_MISSING,
        format!("{setting} is not set"),
        format!("set {setting} in the user config or .rdy/local.yaml"),
    )
}

/// `E_SIGNING_KEY_TYPE` for the key `key` (its fingerprint) of type `key_type`.
pub fn signing_key_type(key: &str, key_type: &str) -> RdyError {
    RdyError::new(
        E_SIGNING_KEY_TYPE,
        format!("{key} has unsupported signing key type {key_type}"),
        SIGNING_KEY_TYPE_FIX,
    )
}

/// `E_NO_AGENT` with one of the closed causes.
pub fn no_agent(cause: NoAgentCause) -> RdyError {
    RdyError::new(
        E_NO_AGENT,
        format!("the SSH agent could not sign: {cause}"),
        NO_AGENT_FIX,
    )
}

/// `E_LIMIT` for a field deeper than [`rdy_model::MAX_FIELD_NESTING`] levels (final review
/// ruling 1): refused before anything is written.
pub fn field_nesting_limit() -> RdyError {
    RdyError::new(
        E_LIMIT,
        rdy_model::field_nesting_message(),
        rdy_model::field_nesting_fix(),
    )
}

/// The field nesting refusal among a write's schema `issues`, if any: it keeps its own code,
/// message and fix (`E_LIMIT`), whatever else the validation found, and lists every issue.
pub(crate) fn nesting_refusal(issues: &[rdy_schema::Issue]) -> Option<RdyError> {
    issues
        .iter()
        .any(|i| {
            i.severity == rdy_schema::Severity::Error
                && i.code == E_LIMIT
                && i.message == rdy_model::field_nesting_message()
        })
        .then(|| {
            let mut e = field_nesting_limit();
            e.issues = issues.to_vec();
            e
        })
}

/// `E_SIG_INVALID` for the signature record `hash`.
pub fn sig_invalid(hash: &str) -> RdyError {
    RdyError::new(
        E_SIG_INVALID,
        format!("signature {hash} is invalid"),
        SIG_INVALID_FIX,
    )
}

/// `E_SIG_OBJECT_MISMATCH` for the signature record `hash`.
pub fn sig_object_mismatch(hash: &str) -> RdyError {
    RdyError::new(
        E_SIG_OBJECT_MISMATCH,
        format!("signature {hash} does not match its subject"),
        SIG_OBJECT_MISMATCH_FIX,
    )
}

/// `W_SIG_UNKNOWN_KEY` for `key` (a fingerprint), `principal` and `namespace`.
pub fn sig_unknown_key(key: &str, principal: &str, namespace: &str) -> RdyError {
    RdyError::new(
        W_SIG_UNKNOWN_KEY,
        format!("key {key} is not trusted for {principal} in {namespace}"),
        SIG_UNKNOWN_KEY_FIX,
    )
}

/// `W_SIGNING_FAILED`, embedding the exact code and message of the first signing error.
pub fn signing_failed(first: &RdyError) -> RdyError {
    RdyError::new(
        W_SIGNING_FAILED,
        format!(
            "the act was saved without signatures: {}: {}",
            first.code, first.message
        ),
        SIGNING_FAILED_FIX,
    )
}

/// `E_LIMIT` for a signing input over `limit`: the numeric limit and its unit, such as
/// `16384 bytes`, `1024 identities` or `4096 signatures per subject`.
pub fn signing_limit(limit: &str) -> RdyError {
    RdyError::new(
        E_LIMIT,
        format!("signing input exceeds {limit}"),
        SIGNING_LIMIT_FIX,
    )
}

/// `E_BAD_INPUT` for a configured key selector of `setting` that is neither a public-key line nor
/// a canonical SHA256 fingerprint.
pub fn signing_selector(setting: &str) -> RdyError {
    RdyError::new(
        E_BAD_INPUT,
        format!("{setting} is not a public key or SHA256 fingerprint"),
        format!("set {setting} to a public key line or its SHA256 fingerprint"),
    )
}

#[derive(Debug, Clone, Serialize)]
pub struct RdyError {
    pub code: &'static str,
    pub message: String,
    pub fix: String,
    pub issues: Vec<Issue>,
    /// A corrected payload the caller can resend, where rdy can compute one safely.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrected: Option<serde_json::Value>,
    /// bwr1: a briefing refusal's ids to brief (`{"ids": [...]}`), replaced by the fresh
    /// briefing itself once a tool expands the error (`brief::expand_error`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub briefing: Option<serde_json::Value>,
    /// Warnings that ride on this refusal (W_DAEMON_BUILD on the first tool result).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Box<Vec<serde_json::Value>>>,
    /// The HTTP status of a reply that was not the hub's, on the uncertain error of a write
    /// step; the caller that rewraps the error names it again. Never serialized.
    #[serde(skip)]
    pub upstream_status: Option<u16>,
    /// The hub's structured over-cap marker on a refused get: the bytes its get cap allows, read
    /// from the error object's `args.get_batch_bytes` of the hub's validation refusal. A fetch
    /// splits its key group on it. Never serialized.
    #[serde(skip)]
    pub hub_get_cap: Option<u64>,
    /// The seconds a busy hub asked a client to wait, as its error object's validated
    /// `retry_after` gave them (1 to 31,536,000). The write outcome lookup reads it to pace its
    /// own retries. Never serialized.
    #[serde(skip)]
    pub upstream_retry_after: Option<u64>,
    /// The hub's own code of a refusal whose code rdy does not know, on the error whose `code` is
    /// then `E_UPSTREAM_REFUSED`. A code of an issue alone does not set it. A pull's held lookup
    /// reads it to name the code in `W_UPSTREAM_HELD_LOOKUP` (D-H67EN). Never serialized.
    #[serde(skip)]
    pub upstream_code: Option<Box<str>>,
}

impl RdyError {
    pub fn new(code: &'static str, message: impl Into<String>, fix: impl Into<String>) -> RdyError {
        RdyError {
            code,
            message: message.into(),
            fix: fix.into(),
            issues: vec![],
            corrected: None,
            briefing: None,
            warnings: None,
            upstream_status: None,
            hub_get_cap: None,
            upstream_retry_after: None,
            upstream_code: None,
        }
    }

    pub fn with_corrected(mut self, v: serde_json::Value) -> RdyError {
        self.corrected = Some(v);
        self
    }
}

/// The most entries a recovery fix lists.
pub const FIX_LIST_MAX: usize = 32;
/// The most Unicode scalar values one listed entry shows.
pub const FIX_ENTRY_MAX: usize = 256;

/// `entry`, cut to [`FIX_ENTRY_MAX`] Unicode scalar values: a longer one keeps 255 and ends with
/// `…`.
pub fn fix_entry(entry: &str) -> String {
    if entry.chars().nth(FIX_ENTRY_MAX).is_none() {
        return entry.to_string();
    }
    let mut cut: String = entry.chars().take(FIX_ENTRY_MAX - 1).collect();
    cut.push('…');
    cut
}

/// The entries of `entries` (`total` of them), at most [`FIX_LIST_MAX`], each cut by
/// [`fix_entry`], joined with `, `; and the sentence to append to the fix when `total` is over
/// the limit (else empty). The iterator is read for its first entries only.
pub fn fix_list<I>(entries: I, total: usize) -> (String, String)
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    let shown: Vec<String> = entries
        .into_iter()
        .take(FIX_LIST_MAX)
        .map(|e| fix_entry(e.as_ref()))
        .collect();
    let more = if total > FIX_LIST_MAX {
        format!(" First {FIX_LIST_MAX} of {total}; read the full list before retrying.")
    } else {
        String::new()
    };
    (shown.join(", "), more)
}

impl fmt::Display for RdyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} (fix: {})", self.code, self.message, self.fix)
    }
}

impl std::error::Error for RdyError {}

impl From<StoreError> for RdyError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Locked(p) => RdyError::new(
                E_LOCKED,
                format!(
                    "the project store at {} is held by another rdy process (the daemon, or a command run with --no-daemon)",
                    rdy_store::pio::display_path(&p)
                ),
                "drop --no-daemon, or stop the daemon with rdy serve --stop",
            ),
            StoreError::SyncBusy(remote) => RdyError::new(
                E_LOCKED,
                rdy_store::sync_state::sync_locked_message(&remote),
                rdy_store::sync_state::SYNC_LOCKED_FIX,
            ),
            StoreError::HeldByReader(p) => RdyError::new(
                E_HELD_BY_READER,
                format!(
                    "the project store at {} is still open in this process through a read state of an earlier open",
                    p.display()
                ),
                HELD_BY_READER_FIX,
            ),
            StoreError::StaleBase {
                id,
                expected,
                actual: Some(actual),
            } => RdyError::new(
                E_STALE_BASE,
                format!(
                    "{id} changed since you read it: your base is {}, current is {}",
                    expected.short(),
                    actual.short()
                ),
                format!("re-read {id} (rdy_context) and retry with base={actual}"),
            ),
            StoreError::StaleBase {
                id,
                expected,
                actual: None,
            } => RdyError::new(
                E_STALE_BASE,
                format!(
                    "{id} was deleted since you read it (your base was {})",
                    expected.short()
                ),
                format!("{id} was deleted since you read it; recreate it or drop this op"),
            ),
            StoreError::DeletedSince(id) => RdyError::new(
                E_STALE_BASE,
                format!(
                    "{id} was deleted in canon after the base this view reads, so this write would bring it back without having seen that delete"
                ),
                format!(
                    "to keep {id}, re-create it from a view that reads canon (a new view, or one with nothing to land); otherwise drop the change that creates it"
                ),
            ),
            StoreError::Frozen(id) => RdyError::new(
                E_FROZEN,
                format!("{id} is an accepted or rejected decision and cannot change"),
                crate::reaffirm::frozen_ways(&id),
            ),
            StoreError::UnknownBlock(id) => RdyError::new(
                E_UNKNOWN_BLOCK,
                format!("no block {id}"),
                "check the id with rdy_read or rdy_overview (rdy ls on the command line)",
            ),
            StoreError::AlreadyExists(id) => RdyError::new(
                E_ALREADY_EXISTS,
                format!("block {id} already exists"),
                "omit id to let rdy generate one",
            ),
            StoreError::NotFound(h) => RdyError::new(
                E_NOT_FOUND,
                format!("object {} not found", h.short()),
                "check the hash",
            ),
            StoreError::UnknownView(v) => RdyError::new(
                E_NOT_FOUND,
                format!("no view {v:?}"),
                "check the view name with rdy status",
            ),
            StoreError::ViewExists(v) => RdyError::new(
                E_VIEW_EXISTS,
                format!("view {v:?} exists"),
                format!("pick a free name, or fork {v} under another name"),
            ),
            StoreError::ViewClosed(v) => RdyError::new(
                E_VIEW_CLOSED,
                format!("view {v:?} is closed"),
                format!(
                    "reopen it with rdy undo --view {v} <close op> (rdy view show {v} lists the ops; on MCP: rdy_view {{op: \"undo\", view: \"{v}\", target: <close op>}}), or fork it (rdy_view {{op: \"fork\", from: \"{v}\", name}})"
                ),
            ),
            StoreError::ProposalMoved { stable, latest } => RdyError::new(
                E_PROPOSAL_MOVED,
                format!(
                    "proposal P-{} moved: its latest version is {}",
                    stable.short(),
                    latest.short()
                ),
                format!(
                    "review the latest version, then approve it as P-{}@<n>",
                    stable.short()
                ),
            ),
            StoreError::EmptyProposal(v) => RdyError::new(
                E_BAD_INPUT,
                format!("a proposal of view {v:?} needs at least one change"),
                format!("rdy view show {v} lists its changes; write to the view first"),
            ),
            StoreError::Conflict { id } => RdyError::new(
                E_STALE_BASE,
                format!("conflict on {id}"),
                format!(
                    "re-read {id} (rdy_context) and retry your change against its current version"
                ),
            ),
            StoreError::MissingFrames { segment, detail } => RdyError::new(
                E_IO,
                format!("the store's log is missing acknowledged writes: {detail}"),
                format!(
                    "restore {} from backup, then reopen; rdy will not rebuild the index over the loss",
                    segment.display()
                ),
            ),
            StoreError::Format { message, fix } => RdyError::new(E_STORE_FORMAT, message, fix),
            StoreError::ParentCycle { message, fix } => RdyError::new(E_BAD_INPUT, message, fix),
            StoreError::Dump { at, what } => RdyError::new(
                E_DUMP,
                format!("the dump is damaged at byte {at}: {what}"),
                "dump the project again; rdy never repairs a dump",
            ),
            StoreError::ChainRules(message) => {
                RdyError::new(E_BAD_RECORD, message, crate::render_source::STRUCTURE_FIX)
            }
            StoreError::Refused(message) => RdyError::new(
                E_BAD_INPUT,
                message,
                "read the current state again and retry against it",
            ),
            StoreError::UndoTooDeep { view, op } => RdyError::new(
                E_LIMIT,
                format!(
                    "view {view:?}: op {} ends a chain of more than 64 undos of undos",
                    op.short()
                ),
                format!(
                    "include or exclude the change directly instead: rdy view include|exclude {view} <change> (MCP: rdy_view include/exclude)"
                ),
            ),
            StoreError::Redacted { request } => RdyError::new(
                E_REDACTED,
                format!("Content removed by redaction {request}."),
                REDACTED_FIX,
            ),
            StoreError::RedactedState => RdyError::new(
                E_REDACTED_STATE,
                "This read state predates content removal.",
                REDACTED_STATE_FIX,
            ),
            StoreError::RedactionHuman => RdyError::new(
                E_REDACTION_HUMAN,
                "Content removal needs a person's approval.",
                REDACTION_HUMAN_FIX,
            ),
            StoreError::RedactionPending => RdyError::new(
                E_REDACTION_PENDING,
                "Content removal was authorized but has not finished.",
                REDACTION_PENDING_FIX,
            ),
            StoreError::RedactionStale => RdyError::new(
                E_REDACTION_STALE,
                "The redaction report changed after the request was recorded.",
                REDACTION_STALE_FIX,
            ),
            StoreError::RedactionCorrupt { segment, offset } => RdyError::new(
                E_REDACTION_CORRUPT,
                format!(
                    "The redaction record does not authorize the missing payload at {segment}:{offset}."
                ),
                REDACTION_CORRUPT_FIX,
            ),
            StoreError::RedactionLimit { limit } => redaction_limit(limit),
            StoreError::ProjectedWrite => RdyError::new(
                E_BAD_INPUT,
                "A read projection cannot be written.",
                "Write a new block version from source content.",
            ),
            StoreError::ReadOnly {
                feature,
                required_rdy,
            } => RdyError::new(
                E_STORE_READ_ONLY,
                format!("store feature {feature} permits reads only"),
                format!("open the project with rdy {required_rdy} or later to write"),
            ),
            StoreError::PortSource => RdyError::new(
                E_STORE_READ_ONLY,
                crate::views::port::PORT_SOURCE_WRITE_MESSAGE,
                crate::views::port::PORT_SOURCE_WRITE_FIX,
            ),
            StoreError::ReadOnlyNoLock => RdyError::new(
                E_STORE_READ_ONLY,
                "the read-only store has no lock file",
                "open the project with the rdy build that wrote it",
            ),
            StoreError::Follower(repo_id) => RdyError::new(
                E_STORE_FOLLOWER,
                format!("this store is a read-only follower of {repo_id}"),
                "write through the source store",
            ),
            StoreError::FollowerMark(reason) => {
                RdyError::new(E_DUMP_CHAIN, reason.to_string(), FOLLOWER_SEED)
            }
            StoreError::FollowerMarkCheckLimit => RdyError::new(
                E_LIMIT,
                "the follower mark check exceeds 100000000 frames",
                "report this as a bug in rdy",
            ),
            StoreError::DedupCorrupt => RdyError::new(
                E_IO,
                "the store span map is damaged",
                "restore the store and its span map from the same backup",
            ),
            StoreError::DedupLimit => RdyError::new(
                E_LIMIT,
                "the store span map exceeds its limits",
                "report this as a bug in rdy",
            ),
            StoreError::UpgradeRequired => RdyError::new(
                E_STORE_FORMAT,
                "the store needs an upgrade before it can open",
                "run the host's store maintenance, or rdy upgrade",
            ),
            e @ StoreError::Upgrade { failure, .. } => RdyError::new(
                match failure {
                    UpgradeFailure::Moved => E_UPGRADE_MOVED,
                    UpgradeFailure::BackupMismatch | UpgradeFailure::BackupFileType => {
                        E_UPGRADE_BACKUP
                    }
                    UpgradeFailure::CheckFailed | UpgradeFailure::FsckFailed => E_UPGRADE_FAILED,
                    UpgradeFailure::Limit => E_LIMIT,
                },
                e.to_string(),
                failure.fix(),
            ),
            StoreError::Io(e) if e.kind() == std::io::ErrorKind::InvalidData => RdyError::new(
                E_IO,
                format!("i/o error: {e}"),
                "the store's log is damaged where the message says: move that segment aside or restore it from backup, then reopen",
            ),
            e @ (StoreError::Io(_) | StoreError::Db(_) | StoreError::Decode(_)) => RdyError::new(
                E_IO,
                e.to_string(),
                "run rdy fsck; if the index is damaged run rdy reindex",
            ),
        }
    }
}

/// This directory is not a working copy: no view is checked out here.
pub const E_WC_NOT_BOUND: &str = "E_WC_NOT_BOUND";
/// The working copy holds edits that the command would overwrite.
pub const E_WC_DIRTY: &str = "E_WC_DIRTY";
/// A file a person made sits where checkout wants to write.
pub const E_WC_OCCUPIED: &str = "E_WC_OCCUPIED";
/// The working copy is behind its view: update it first.
pub const E_WC_STALE: &str = "E_WC_STALE";
/// The working copy holds conflicts that are not resolved.
pub const E_WC_CONFLICT: &str = "E_WC_CONFLICT";
/// The files cannot be committed as they are (each problem is an issue).
pub const E_WC_INVALID: &str = "E_WC_INVALID";
/// Another rdy command is using this working copy.
pub const E_WC_LOCKED: &str = "E_WC_LOCKED";
/// Diagnostic: a supporting block (a decision, a question) was put in a doc file.
pub const E_WC_SUPPORTING: &str = "E_WC_SUPPORTING";
/// Diagnostic: a file holds a field or link that lives only in the store.
pub const E_WC_STORE_ONLY: &str = "E_WC_STORE_ONLY";
/// Diagnostic: a file in the working tree is not tracked.
pub const W_WC_UNTRACKED: &str = "W_WC_UNTRACKED";
/// Diagnostic: a block moved into a file that is not staged.
pub const W_WC_UNSTAGED_MOVE: &str = "W_WC_UNSTAGED_MOVE";
/// Diagnostic: the commit's write-back left a path as it was, because it holds what the commit
/// did not record (a file rdy does not track, or later edits).
pub const W_WC_KEPT: &str = "W_WC_KEPT";

/// A local hook (D-NNQ0A, D-GHR0Y): an agent edited working-copy files directly instead of
/// writing through rdy's tools. A warning only; the edit stands.
pub const W_HOOK_DIRECT_EDIT: &str = "W_HOOK_DIRECT_EDIT";
/// A local hook (D-54CKQ, D-DC5D1): a commit touches code anchored to a decision and its message
/// has no `Implements:` value. A warning only; the commit goes ahead.
pub const W_HOOK_NO_CITATION: &str = "W_HOOK_NO_CITATION";
/// A local hook could not check its action; the check is incomplete, never clean.
pub const W_HOOK_UNAVAILABLE: &str = "W_HOOK_UNAVAILABLE";
/// A hook install or remove left a file as it was.
pub const W_HOOK_CONFLICT: &str = "W_HOOK_CONFLICT";
/// `W_HOOK_DIRECT_EDIT`'s message.
pub const HOOK_DIRECT_EDIT_MESSAGE: &str = "An agent edited rdy working-copy files directly.";
/// `W_HOOK_DIRECT_EDIT`'s fix.
pub const HOOK_DIRECT_EDIT_FIX: &str =
    "Read and write through rdy's tools. Call rdy_instructions and load rdy:write.";
/// `W_HOOK_NO_CITATION`'s message.
pub const HOOK_NO_CITATION_MESSAGE: &str =
    "This commit touches code anchored to a decision and has no Implements trailer.";
/// `W_HOOK_NO_CITATION`'s fix.
pub const HOOK_NO_CITATION_FIX: &str = "Review the design with rdy_brief on the changed code paths, then cite the blocks this commit implements.";
/// `W_HOOK_UNAVAILABLE`'s message; `<reason>` is one of the fixed unavailable reasons.
pub const HOOK_UNAVAILABLE_MESSAGE: &str = "The rdy hook could not check this action: <reason>.";
/// `W_HOOK_UNAVAILABLE`'s fix.
pub const HOOK_UNAVAILABLE_FIX: &str =
    "Continue your work. Run the hook check again when rdy and the project are available.";
/// `W_HOOK_CONFLICT`'s message; `<path>` is the file left as it was, `<reason>` one of the fixed
/// conflict reasons.
pub const HOOK_CONFLICT_MESSAGE: &str = "The rdy hook left <path> unchanged: <reason>.";
/// `W_HOOK_CONFLICT`'s fix.
pub const HOOK_CONFLICT_FIX: &str =
    "Review the existing file, then install or remove the rdy hook explicitly.";
/// The `E_BAD_INPUT` message of a hook install or remove on a host that has no local hooks.
pub const HOOK_HOST_ABSENT_MESSAGE: &str = "This host cannot install local hooks.";
/// The fix of a hook install or remove on a host that has no local hooks.
pub const HOOK_HOST_ABSENT_FIX: &str = "Use rdy setup on the machine that holds the checkout.";
/// The `E_BAD_INPUT` message of a hook request that is no documented form; `<reason>` says why.
pub const HOOK_FORM_MESSAGE: &str = "Invalid rdy_hook form: <reason>.";
/// The fix of a hook request that is no documented form.
pub const HOOK_FORM_FIX: &str = "Use one documented check, install or remove form.";
/// The `E_LIMIT` message of a hook input over a bound; `<limit>` and `<unit>` name the bound.
pub const HOOK_LIMIT_MESSAGE: &str = "The hook input exceeds <limit> <unit>.";
/// The fix of a hook input over a bound.
pub const HOOK_LIMIT_FIX: &str = "Pass a smaller hook input.";

/// The live site is not available to this session: it runs without a daemon, or the daemon's
/// site is off.
pub const E_SITE: &str = "E_SITE";
/// The live site is open to the network (`serve.site_lan`), or could not be limited to this
/// machine as asked.
pub const W_SITE_LAN: &str = "W_SITE_LAN";
/// A live profile site warns: it links a block the profile does not show, or it is a
/// profile-only site, whose reader can still read everything the project holds (D-DK03K). It is
/// a name for the descriptive error table; a reply carries its warnings as text, with no code.
pub const W_SITE_PROFILE: &str = "W_SITE_PROFILE";
/// A Mermaid diagram does not parse (or is over an input bound), so the render shows it as its
/// code block. A name for the descriptive error table; the render's warnings array carries the
/// message as text, with no code.
pub const W_DIAGRAM_INVALID: &str = "W_DIAGRAM_INVALID";
/// A Mermaid diagram whose header keyword names a type rdy does not draw shows its source as a
/// code block. A name for the descriptive error table; the render carries the message as text.
pub const W_DIAGRAM_UNSUPPORTED: &str = "W_DIAGRAM_UNSUPPORTED";
/// The drawn SVG of a diagram fails rdy's checks, so the render shows its source as a code
/// block. A name for the descriptive error table; the render carries the message as text.
pub const W_DIAGRAM_FAILED: &str = "W_DIAGRAM_FAILED";

/// A file that is not a dump this rdy reads, a damaged dump, or a loaded project that fails fsck.
pub const E_DUMP: &str = "E_DUMP";
/// A dump chain whose files do not follow one another, or an export that does not continue the
/// chain it names. Built by [`crate::dump_error`].
pub const E_DUMP_CHAIN: &str = "E_DUMP_CHAIN";
/// A load stop the dump chain does not hold. Built by [`crate::dump_error`].
pub const E_LOAD_STOP: &str = "E_LOAD_STOP";
/// The store changed after its upgrade was planned.
pub const E_UPGRADE_MOVED: &str = "E_UPGRADE_MOVED";
/// The upgrade backup is incomplete or does not match the store, or the store holds a link or
/// a special file.
pub const E_UPGRADE_BACKUP: &str = "E_UPGRADE_BACKUP";
/// The upgrade batch is durable, but the store check or fsck failed.
pub const E_UPGRADE_FAILED: &str = "E_UPGRADE_FAILED";
/// A normal open of, or a write to, a read-only follower (D-AA4FD).
pub const E_STORE_FOLLOWER: &str = "E_STORE_FOLLOWER";
/// A write to a store with an unknown read-only feature, or a read-only open of a store with no
/// lock file.
pub const E_STORE_READ_ONLY: &str = "E_STORE_READ_ONLY";

/// The session actor is not in the hub's `human:`, `agent:` or `ci:` form, an agent session
/// claims a human actor, or a human claim is not bound to the install's account handle. Built by
/// [`actor_unbound`].
pub const E_ACTOR_UNBOUND: &str = "E_ACTOR_UNBOUND";
/// A hub command names no remote, and none is the share remote or the only remote.
pub const E_REMOTE_REQUIRED: &str = "E_REMOTE_REQUIRED";
/// A second share remote would be added.
pub const E_REMOTE_EXISTS: &str = "E_REMOTE_EXISTS";
/// A hub request destination outside its install's origin fence. Built by [`upstream_origin`]
/// and [`upstream_publish_origin`].
pub const E_UPSTREAM_ORIGIN: &str = "E_UPSTREAM_ORIGIN";
/// A hub token that fails the token form check.
pub const E_UPSTREAM_TOKEN: &str = "E_UPSTREAM_TOKEN";
/// The install has no usable sign-in. Built by [`upstream_auth`].
pub const E_UPSTREAM_AUTH: &str = "E_UPSTREAM_AUTH";
/// A hub reply outside the client contract.
pub const E_UPSTREAM_PROTOCOL: &str = "E_UPSTREAM_PROTOCOL";
/// A hub request that failed before the hub could act on it.
pub const E_UPSTREAM_TRANSPORT: &str = "E_UPSTREAM_TRANSPORT";
/// The hub refused the request.
pub const E_UPSTREAM_REFUSED: &str = "E_UPSTREAM_REFUSED";
/// A hub request whose reply was lost after it was sent: it may have completed.
pub const E_UPSTREAM_UNCERTAIN: &str = "E_UPSTREAM_UNCERTAIN";
/// A sign-in without a matching confirmation of its host card.
pub const E_UPSTREAM_CONFIRM_HOST: &str = "E_UPSTREAM_CONFIRM_HOST";
/// The configured CA file cannot be read or holds no usable certificate.
pub const E_UPSTREAM_CA: &str = "E_UPSTREAM_CA";
/// The SSH agent's proof for a key binding fails its check.
pub const E_UPSTREAM_KEY_PROOF: &str = "E_UPSTREAM_KEY_PROOF";
/// The hub refused the request's actor claim.
pub const E_UPSTREAM_ACTOR_CLAIM: &str = "E_UPSTREAM_ACTOR_CLAIM";
/// The account's hub handle changed. Built by [`upstream_handle_changed`].
pub const W_UPSTREAM_HANDLE_CHANGED: &str = "W_UPSTREAM_HANDLE_CHANGED";
/// The local credential was removed but the hub did not confirm the sign-out. Built by
/// [`upstream_signout_local`].
pub const W_UPSTREAM_SIGNOUT_LOCAL: &str = "W_UPSTREAM_SIGNOUT_LOCAL";
/// A URL clone whose hub repo holds gate settings for another pack: the clone uses rdy's
/// default pack (D-FYSG5).
pub const W_UPSTREAM_PACK_MISMATCH: &str = "W_UPSTREAM_PACK_MISMATCH";
/// A pull whose lookup of the held push the hub refused: `held` stays and the pull goes on
/// (D-H67EN).
pub const W_UPSTREAM_HELD_LOOKUP: &str = "W_UPSTREAM_HELD_LOOKUP";

/// The message of `E_ACTOR_UNBOUND`.
pub const ACTOR_UNBOUND_MESSAGE: &str = "the session actor is not a hub actor";
/// The fix of `E_ACTOR_UNBOUND`.
pub const ACTOR_UNBOUND_FIX: &str =
    "set an actor in the hub's human, agent or ci form, then try again";
/// The message of `E_REMOTE_REQUIRED`.
pub const REMOTE_REQUIRED_MESSAGE: &str = "no remote was selected";
/// The fix of `E_REMOTE_REQUIRED`.
pub const REMOTE_REQUIRED_FIX: &str = "pass --remote, or configure one share remote or one remote";
/// The message of `E_REMOTE_EXISTS`.
pub const REMOTE_EXISTS_MESSAGE: &str = "a share remote already exists";
/// The fix of `E_REMOTE_EXISTS`.
pub const REMOTE_EXISTS_FIX: &str = "change its mode before adding another share remote";
/// The fix of `E_UPSTREAM_ORIGIN` for sign-in and key requests, which stay on the install even
/// when it has pinned origins.
pub const UPSTREAM_ORIGIN_FIX: &str = "use the install origin";
/// The fix of `E_UPSTREAM_ORIGIN` where a pinned origin is trusted: the origin fence and uploads.
pub const UPSTREAM_PUBLISH_ORIGIN_FIX: &str = "use the install origin, or add its destination to the pinned origins of this install (hub.installs.<install>.pinned_origins)";
/// The message of the `E_IO` refusal of an upload body. Built by [`upload_body`].
pub const UPLOAD_BODY_MESSAGE: &str = "the upload body does not match its declared length";
/// The fix of the `E_IO` refusal of an upload body.
pub const UPLOAD_BODY_FIX: &str = "check that the upload source is unchanged, then try again";
/// The message of `E_UPSTREAM_TOKEN`.
pub const UPSTREAM_TOKEN_MESSAGE: &str = "the hub token has an invalid form";
/// The fix of `E_UPSTREAM_TOKEN`.
pub const UPSTREAM_TOKEN_FIX: &str = "sign in to this install again";
/// The fix of `E_UPSTREAM_AUTH`.
pub const UPSTREAM_AUTH_FIX: &str = "start a new sign-in for this install";
/// The message of `E_UPSTREAM_PROTOCOL`.
pub const UPSTREAM_PROTOCOL_MESSAGE: &str = "the hub reply does not match the client contract";
/// The fix of `E_UPSTREAM_PROTOCOL`.
pub const UPSTREAM_PROTOCOL_FIX: &str = "check that this rdy version supports the hub's API";
/// The message of `E_UPSTREAM_TRANSPORT`.
pub const UPSTREAM_TRANSPORT_MESSAGE: &str = "the hub request failed";
/// The fix of `E_UPSTREAM_TRANSPORT`.
pub const UPSTREAM_TRANSPORT_FIX: &str =
    "check the install address, network and CA setting, then try again";
/// rdy's own message of `E_UPSTREAM_REFUSED`. For a hub code rdy does not know that comes with
/// the hub's words, the message goes on with `with <code>: <the hub's message>` (D-VYRZC).
pub const UPSTREAM_REFUSED_MESSAGE: &str = "the hub refused the request";
/// rdy's own fix of `E_UPSTREAM_REFUSED`. For a hub code rdy does not know that comes with the
/// hub's words, the fix is the hub's instead (D-VYRZC).
pub const UPSTREAM_REFUSED_FIX: &str = "check the account's access on the hub before trying again";
/// The message of `E_UPSTREAM_UNCERTAIN`.
pub const UPSTREAM_UNCERTAIN_MESSAGE: &str = "the hub request may have completed";
/// The fix of `E_UPSTREAM_UNCERTAIN`.
pub const UPSTREAM_UNCERTAIN_FIX: &str = "check its state on the hub before trying again";
/// The message of `E_UPSTREAM_CONFIRM_HOST`.
pub const UPSTREAM_CONFIRM_HOST_MESSAGE: &str = "the install host has not been confirmed";
/// The fix of `E_UPSTREAM_CONFIRM_HOST`.
pub const UPSTREAM_CONFIRM_HOST_FIX: &str =
    "show the sign-in card, then relay the answer with its card_hash";
/// The message of `E_UPSTREAM_CA`.
pub const UPSTREAM_CA_MESSAGE: &str = "the configured CA file cannot be used";
/// The fix of `E_UPSTREAM_CA`.
pub const UPSTREAM_CA_FIX: &str =
    "set ca_file to an absolute path to a valid PEM certificate bundle in user config";
/// The message of `E_UPSTREAM_KEY_PROOF`.
pub const UPSTREAM_KEY_PROOF_MESSAGE: &str = "the agent's key proof is invalid";
/// The fix of `E_UPSTREAM_KEY_PROOF`.
pub const UPSTREAM_KEY_PROOF_FIX: &str =
    "check the configured public key and SSH agent, then bind again";
/// The message of `E_UPSTREAM_ACTOR_CLAIM`.
pub const UPSTREAM_ACTOR_CLAIM_MESSAGE: &str = "the hub refused the actor claim";
/// The fix of `E_UPSTREAM_ACTOR_CLAIM`.
pub const UPSTREAM_ACTOR_CLAIM_FIX: &str =
    "check the current account handle and session actor, then try again";
/// The message of `W_UPSTREAM_SIGNOUT_LOCAL`.
pub const UPSTREAM_SIGNOUT_LOCAL_MESSAGE: &str =
    "the local credential was removed; hub sign-out was not confirmed";
/// The fix of `W_UPSTREAM_SIGNOUT_LOCAL`.
pub const UPSTREAM_SIGNOUT_LOCAL_FIX: &str = "end the credential on the hub if it is still active";
/// The message of `W_UPSTREAM_PACK_MISMATCH`.
pub const UPSTREAM_PACK_MISMATCH_MESSAGE: &str =
    "hub repo <url> holds gate settings for another pack, so this clone uses rdy's default pack";
/// The fix of `W_UPSTREAM_PACK_MISMATCH`.
pub const UPSTREAM_PACK_MISMATCH_FIX: &str =
    "push the project to the hub repo again from a machine that has its pack, then clone again";
/// The message of `W_UPSTREAM_HELD_LOOKUP`.
pub const UPSTREAM_HELD_LOOKUP_MESSAGE: &str =
    "the outcome of held push <push> could not be read: <code>";
/// The fix of `W_UPSTREAM_HELD_LOOKUP` for a hub code with no fix; else the hub's fix.
pub const UPSTREAM_HELD_LOOKUP_FIX: &str = "pull again later";

/// `E_ACTOR_UNBOUND`.
pub fn actor_unbound() -> RdyError {
    RdyError::new(E_ACTOR_UNBOUND, ACTOR_UNBOUND_MESSAGE, ACTOR_UNBOUND_FIX)
}

/// `E_REMOTE_REQUIRED`.
pub fn remote_required() -> RdyError {
    RdyError::new(
        E_REMOTE_REQUIRED,
        REMOTE_REQUIRED_MESSAGE,
        REMOTE_REQUIRED_FIX,
    )
}

/// `E_REMOTE_EXISTS`.
pub fn remote_exists() -> RdyError {
    RdyError::new(E_REMOTE_EXISTS, REMOTE_EXISTS_MESSAGE, REMOTE_EXISTS_FIX)
}

/// `E_UPSTREAM_ORIGIN` for `install`, a canonical origin: a sign-in or key request, which only
/// the install itself may receive. It never names the destination.
pub fn upstream_origin(install: &str) -> RdyError {
    RdyError::new(
        E_UPSTREAM_ORIGIN,
        format!("the request destination is not trusted for {install}"),
        UPSTREAM_ORIGIN_FIX,
    )
}

/// `E_UPSTREAM_ORIGIN` for `install`, a canonical origin, where the install's pinned origins are
/// trusted too: the origin fence's own refusal and an upload's. It never names the destination.
pub fn upstream_publish_origin(install: &str) -> RdyError {
    RdyError::new(
        E_UPSTREAM_ORIGIN,
        format!("the request destination is not trusted for {install}"),
        UPSTREAM_PUBLISH_ORIGIN_FIX,
    )
}

/// `E_IO`: an upload body that ended before its declared length, ran past it or could not be
/// read. The request it began is never completed; no reader text is kept.
pub fn upload_body() -> RdyError {
    RdyError::new(E_IO, UPLOAD_BODY_MESSAGE, UPLOAD_BODY_FIX)
}

/// `E_UPSTREAM_TOKEN`. It never names the token.
pub fn upstream_token() -> RdyError {
    RdyError::new(E_UPSTREAM_TOKEN, UPSTREAM_TOKEN_MESSAGE, UPSTREAM_TOKEN_FIX)
}

/// `E_UPSTREAM_AUTH` for `install`, a canonical origin.
pub fn upstream_auth(install: &str) -> RdyError {
    RdyError::new(
        E_UPSTREAM_AUTH,
        format!("sign-in is required for {install}"),
        UPSTREAM_AUTH_FIX,
    )
}

/// `E_UPSTREAM_PROTOCOL`. It never quotes the reply.
pub fn upstream_protocol() -> RdyError {
    RdyError::new(
        E_UPSTREAM_PROTOCOL,
        UPSTREAM_PROTOCOL_MESSAGE,
        UPSTREAM_PROTOCOL_FIX,
    )
}

/// `E_UPSTREAM_TRANSPORT`. It never quotes the library error.
pub fn upstream_transport() -> RdyError {
    RdyError::new(
        E_UPSTREAM_TRANSPORT,
        UPSTREAM_TRANSPORT_MESSAGE,
        UPSTREAM_TRANSPORT_FIX,
    )
}

/// `E_UPSTREAM_REFUSED` with rdy's own text, which never quotes the hub. A hub refusal with a
/// code rdy does not know quotes it instead (`hub_publish_wire`, D-VYRZC).
pub fn upstream_refused() -> RdyError {
    RdyError::new(
        E_UPSTREAM_REFUSED,
        UPSTREAM_REFUSED_MESSAGE,
        UPSTREAM_REFUSED_FIX,
    )
}

/// `E_UPSTREAM_UNCERTAIN`.
/// `E_UPSTREAM_UNCERTAIN` for the sync write of push `push` (D-H0BZN).
pub fn sync_uncertain(push: &str) -> RdyError {
    RdyError::new(
        E_UPSTREAM_UNCERTAIN,
        SYNC_UNCERTAIN_MESSAGE.replace("<push>", push),
        SYNC_UNCERTAIN_FIX.replace("<push>", push),
    )
}

pub fn upstream_uncertain() -> RdyError {
    RdyError::new(
        E_UPSTREAM_UNCERTAIN,
        UPSTREAM_UNCERTAIN_MESSAGE,
        UPSTREAM_UNCERTAIN_FIX,
    )
}

/// `E_UPSTREAM_CONFIRM_HOST`.
pub fn upstream_confirm_host() -> RdyError {
    RdyError::new(
        E_UPSTREAM_CONFIRM_HOST,
        UPSTREAM_CONFIRM_HOST_MESSAGE,
        UPSTREAM_CONFIRM_HOST_FIX,
    )
}

/// `E_UPSTREAM_CA`. It never names the file or quotes its parser.
pub fn upstream_ca() -> RdyError {
    RdyError::new(E_UPSTREAM_CA, UPSTREAM_CA_MESSAGE, UPSTREAM_CA_FIX)
}

/// `E_UPSTREAM_KEY_PROOF`.
pub fn upstream_key_proof() -> RdyError {
    RdyError::new(
        E_UPSTREAM_KEY_PROOF,
        UPSTREAM_KEY_PROOF_MESSAGE,
        UPSTREAM_KEY_PROOF_FIX,
    )
}

/// `E_UPSTREAM_ACTOR_CLAIM`.
pub fn upstream_actor_claim() -> RdyError {
    RdyError::new(
        E_UPSTREAM_ACTOR_CLAIM,
        UPSTREAM_ACTOR_CLAIM_MESSAGE,
        UPSTREAM_ACTOR_CLAIM_FIX,
    )
}

/// `W_UPSTREAM_HANDLE_CHANGED` from the validated handle `old` to the validated handle `new`, as
/// a warning issue.
pub fn upstream_handle_changed(old: &str, new: &str) -> Issue {
    Issue {
        severity: rdy_schema::Severity::Warning,
        code: W_UPSTREAM_HANDLE_CHANGED,
        block: None,
        message: format!("the hub handle changed from {old} to {new}"),
        fix: format!("use human:{new} for this install"),
    }
}

/// `W_HUB_FLOOR` for `feature`, which remote `remote`'s hub at `rdy` does not know, as a warning
/// issue; the fix is the push refusal's.
pub fn hub_floor_warning(remote: &str, rdy: &str, feature: &str) -> Issue {
    Issue {
        severity: rdy_schema::Severity::Warning,
        code: W_HUB_FLOOR,
        block: None,
        message: HUB_FLOOR_WRITE_MESSAGE
            .replace("<remote>", remote)
            .replace("<hub rdy>", rdy)
            .replace("<feature>", feature),
        fix: HUB_FLOOR_FIX.to_string(),
    }
}

/// `W_UPSTREAM_SIGNOUT_LOCAL`, as a warning issue.
pub fn upstream_signout_local() -> Issue {
    Issue {
        severity: rdy_schema::Severity::Warning,
        code: W_UPSTREAM_SIGNOUT_LOCAL,
        block: None,
        message: UPSTREAM_SIGNOUT_LOCAL_MESSAGE.to_string(),
        fix: UPSTREAM_SIGNOUT_LOCAL_FIX.to_string(),
    }
}

/// Every error code the engine defines: each `E_*` constant of this module and the briefing's
/// two. It is the engine's whole static error set, not one feature's subset.
const CORE_ERROR_CODES: [&str; 120] = [
    E_LOCKED,
    E_HELD_BY_READER,
    E_NO_PROJECT,
    E_CONFIG,
    E_PERMISSION,
    E_SELF_REVIEW,
    E_REVIEW_INVALID,
    E_REVIEW_STALE,
    E_VIEW_OWNER,
    E_BAD_INPUT,
    E_VALIDATION,
    E_UNKNOWN_REF,
    E_FOREIGN_VERSION,
    E_FOREIGN_READ_ONLY,
    E_INSTRUCTION_LOCKED,
    E_UNKNOWN_BLOCK,
    E_ALREADY_EXISTS,
    E_STALE_BASE,
    E_FROZEN,
    E_HAS_CHILDREN,
    E_NOT_FOUND,
    E_IO,
    E_RESERVED_VIEW,
    E_TAG_EXISTS,
    E_BAD_RECORD,
    E_UNRESOLVED_REF,
    E_STREAM_TRUNCATED,
    E_STREAM_PURPOSE,
    E_REPO_MISMATCH,
    E_BAD_TAG_NAME,
    E_VERSION_ORDER,
    E_BAD_NAME,
    E_PATH_CLASH,
    E_FILE_FORMAT,
    E_ALREADY_LANDED,
    E_ORDER_DEPTH,
    E_STORE_FORMAT,
    E_INTERNAL,
    E_LIMIT,
    E_KEY_CLASH,
    E_VIEW_EXISTS,
    E_VIEW_CLOSED,
    E_PROPOSAL_MOVED,
    E_EXCEPTION_OPEN,
    E_PROPOSAL_NOT_READY,
    E_POLICY_HUMAN,
    E_COVERAGE_LOWERED,
    E_ITEM_MOVED,
    E_HAS_DEPENDENTS,
    E_DEPS_MISSING,
    E_CONFLICT_UNRESOLVED,
    E_BLOCKING_TENSION,
    E_UNDO_BLOCKED,
    E_UNDO_LANDING,
    E_NOTHING_TO_UNDO,
    E_PAGE_STALE,
    E_ALT_UNCHOSEN,
    E_ALT_MEMBER,
    E_ALT_CHOSEN,
    E_ALT_DECISION,
    E_RULE_CHECK,
    E_INTENT_EXPIRED,
    E_PLAN_ITEM,
    E_DEFERRAL_OPEN,
    E_PLAN_OPEN,
    E_REDACTION_TARGET,
    E_REDACTION_LIMIT,
    E_REDACTION_REASON,
    E_REDACTION_STALE,
    E_REDACTION_HUMAN,
    E_REDACTION_PENDING,
    E_REDACTION_CORRUPT,
    E_REDACTED_STATE,
    E_REDACTED,
    E_REDACTION_BUDGET,
    E_PUBLICATION_REFERENCE,
    E_PUBLICATION_BASELINE,
    E_VIEW_DIVERGED,
    E_DIVERGED,
    E_SIGNING_KEY_MISSING,
    E_SIGNING_KEY_TYPE,
    E_NO_AGENT,
    E_ELICITATION_UNAVAILABLE,
    E_SIG_INVALID,
    E_SIG_OBJECT_MISMATCH,
    E_WC_NOT_BOUND,
    E_WC_DIRTY,
    E_WC_OCCUPIED,
    E_WC_STALE,
    E_WC_CONFLICT,
    E_WC_INVALID,
    E_WC_LOCKED,
    E_WC_SUPPORTING,
    E_WC_STORE_ONLY,
    E_SITE,
    E_DUMP,
    E_DUMP_CHAIN,
    E_LOAD_STOP,
    E_ACTOR_UNBOUND,
    E_REMOTE_REQUIRED,
    E_REMOTE_EXISTS,
    E_UPSTREAM_ORIGIN,
    E_UPSTREAM_TOKEN,
    E_UPSTREAM_AUTH,
    E_UPSTREAM_PROTOCOL,
    E_UPSTREAM_TRANSPORT,
    E_UPSTREAM_REFUSED,
    E_UPSTREAM_UNCERTAIN,
    E_UPSTREAM_CONFIRM_HOST,
    E_UPSTREAM_CA,
    E_UPSTREAM_KEY_PROOF,
    E_UPSTREAM_ACTOR_CLAIM,
    E_UPGRADE_MOVED,
    E_UPGRADE_BACKUP,
    E_UPGRADE_FAILED,
    E_STORE_FOLLOWER,
    E_STORE_READ_ONLY,
    E_HISTORY_PENDING,
    crate::brief::E_BRIEF_REQUIRED,
    crate::brief::E_BRIEF_STALE,
];

/// The engine's own static spelling of `code` when it is one of its error codes, else `None`.
/// A hub reply's core code reaches the caller unchanged through it (hub r-QNT1T); the constants
/// stay the source of the spelling, and nothing is allocated or leaked.
pub fn core_error_code(code: &str) -> Option<&'static str> {
    CORE_ERROR_CODES.iter().copied().find(|c| *c == code)
}

/// The most issue codes [`issue_code`] keeps a spelling of, and the longest it keeps. A daemon of
/// this rdy sends far fewer: this bounds what a reply can make this process hold.
const MAX_ISSUE_CODES: usize = 1_024;
const MAX_ISSUE_CODE_BYTES: usize = 64;

/// A static spelling of an issue code a daemon's reply names. Issue codes are spelled across the
/// engine and the schema, with no one list to look them up in, so a new one is kept once. A code
/// outside the code form, or past the bound, reads `E_INTERNAL`.
fn issue_code(code: &str) -> &'static str {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    if let Some(c) = core_error_code(code) {
        return c;
    }
    let form = !code.is_empty()
        && code.len() <= MAX_ISSUE_CODE_BYTES
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if !form {
        return E_INTERNAL;
    }
    let mut seen = SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(c) = seen.get(code) {
        return c;
    }
    if seen.len() >= MAX_ISSUE_CODES {
        return E_INTERNAL;
    }
    let kept: &'static str = Box::leak(code.to_string().into_boxed_str());
    seen.insert(kept);
    kept
}

/// One issue of a daemon's reply, as [`Issue`] serializes it.
fn issue_of_reply(v: &serde_json::Value) -> Issue {
    let text = |k: &str| {
        v.get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    };
    Issue {
        severity: if text("severity") == "warning" {
            rdy_schema::Severity::Warning
        } else {
            rdy_schema::Severity::Error
        },
        code: issue_code(text("code")),
        block: v
            .get("block")
            .and_then(serde_json::Value::as_str)
            .and_then(|b| rdy_model::BlockId::parse(b).ok()),
        message: text("message").to_string(),
        fix: text("fix").to_string(),
    }
}

impl RdyError {
    /// This error with the diagnostic members of a daemon's reply, as a refusal carries them over
    /// its connection: `issues`, `corrected`, `briefing` and `warnings`. It keeps the code, the
    /// message and the fix.
    pub fn with_reply_members(
        mut self,
        members: &serde_json::Map<String, serde_json::Value>,
    ) -> RdyError {
        if let Some(list) = members.get("issues").and_then(serde_json::Value::as_array) {
            self.issues = list.iter().map(issue_of_reply).collect();
        }
        self.corrected = members.get("corrected").cloned();
        self.briefing = members.get("briefing").cloned();
        if let Some(list) = members
            .get("warnings")
            .and_then(serde_json::Value::as_array)
        {
            self.warnings = Some(Box::new(list.clone()));
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn rtc4_reply_members_are_kept_and_their_codes_are_bounded() {
        let members = serde_json::json!({
            "issues": [
                {"severity": "warning", "code": "W_RTC4_KEPT", "block": null, "message": "m", "fix": "f"},
                {"severity": "error", "code": E_VALIDATION, "block": "not a block", "message": "n", "fix": "g"},
                {"severity": "error", "code": "not a code", "message": "o", "fix": "h"},
                {"severity": "error", "code": "W_".repeat(40), "message": "p", "fix": "i"},
            ],
            "corrected": {"state": "normal_path"},
            "briefing": {"ids": ["a"]},
            "warnings": [{"code": "W_ONE"}],
        });
        let e = RdyError::new(E_STALE_BASE, "kept", "kept too")
            .with_reply_members(members.as_object().unwrap());
        assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            (E_STALE_BASE, "kept", "kept too")
        );
        let codes: Vec<&str> = e.issues.iter().map(|i| i.code).collect();
        assert_eq!(codes, ["W_RTC4_KEPT", E_VALIDATION, E_INTERNAL, E_INTERNAL]);
        assert_eq!(e.issues[0].severity, rdy_schema::Severity::Warning);
        assert_eq!(e.issues[3].message, "p");
        assert_eq!(
            e.corrected,
            Some(serde_json::json!({"state": "normal_path"}))
        );
        assert_eq!(e.briefing, Some(serde_json::json!({"ids": ["a"]})));
        assert_eq!(
            e.warnings.as_deref(),
            Some(&vec![serde_json::json!({"code": "W_ONE"})])
        );
        // the same code keeps the same spelling
        assert!(std::ptr::eq(
            issue_code("W_RTC4_KEPT"),
            issue_code("W_RTC4_KEPT")
        ));
    }

    #[test]
    fn ok5_upgrade_failures_keep_their_rows() {
        let name = format!(".store-upgrade-{}-{}", "a".repeat(64), "b".repeat(64));
        let backup = PathBuf::from("/somewhere/.rdy").join(&name);
        let of = |failure, backup: Option<PathBuf>| {
            let e = RdyError::from(StoreError::Upgrade {
                failure,
                backup,
                detail: None,
            });
            (e.code, e.message, e.fix)
        };
        let moved = "the store changed after the upgrade was planned";
        assert_eq!(
            of(UpgradeFailure::Moved, None),
            (
                E_UPGRADE_MOVED,
                moved.to_string(),
                "run rdy_upgrade with dry_run true, or rdy upgrade --dry-run, then retry".into()
            )
        );
        let mismatch = "the upgrade backup is incomplete or does not match the store";
        assert_eq!(
            of(UpgradeFailure::BackupMismatch, Some(backup.clone())),
            (
                E_UPGRADE_BACKUP,
                format!("{mismatch}; backup: {name}"),
                "move the incomplete backup aside, then retry".into()
            )
        );
        assert_eq!(
            of(UpgradeFailure::BackupFileType, None),
            (
                E_UPGRADE_BACKUP,
                "the store contains a link or a special file".into(),
                "remove the link or special file, then retry the upgrade".into()
            )
        );
        let failed = "the upgrade batch is durable, but the store check failed";
        for f in [UpgradeFailure::CheckFailed, UpgradeFailure::FsckFailed] {
            assert_eq!(
                of(f, Some(backup.clone())),
                (
                    E_UPGRADE_FAILED,
                    format!("{failed}; backup: {name}"),
                    "stop the daemon and restore the backup before retrying".into()
                ),
                "{f:?}"
            );
        }
        assert_eq!(
            of(UpgradeFailure::Limit, None),
            (
                E_LIMIT,
                "the upgrade backup exceeds its file or path limit".into(),
                "reduce the store's extra files, then retry".into()
            )
        );
        // the message names the backup, never the host path it is at
        let (_, message, _) = of(UpgradeFailure::CheckFailed, Some(backup));
        assert!(!message.contains("/somewhere"), "{message}");
        // I/O errors keep E_IO
        let io = RdyError::from(StoreError::Io(std::io::Error::other("disk")));
        assert_eq!(io.code, E_IO);
    }
}
