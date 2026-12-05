//! The closure of a tag (D-Q0AVZ): every portable object a receiver needs to hold a tag's
//! history, in dependency order, as one sync batch carries it (`crate::sync_stream`).
//!
//! # What the closure holds
//!
//! The walk starts at the root TAG and follows each record's object links (`portable_refs_of`;
//! a dropped object's link is its residue). Identity hashes (pins, card and report hashes,
//! residue identities, pair and content keys) are no links. A kind-None link resolves to the one
//! stored object of that hash; two are `ambiguous object kind`.
//!
//! Reverse attachments join it, because no forward link reaches them:
//!
//! - every ANSWER that targets a closure landing or tag;
//! - every SIGNATURE whose subject is a closure landing or the root tag (D-1Z951), read with
//!   `signatures_before`; its subject link then orders it after its subject;
//! - the sealed PLAN of every closure landing (`plan_of_landing`; D-4JMPH): its own links bring
//!   its chain (`stable`, `prev`), its proposal versions and the answers its seal names. No
//!   unsealed plan of a view is an attachment;
//! - the ANSWER that the source ref `answer/tag:<root name>` names, when it has act Tag and item
//!   `tag:<root name>` (O11): a relayed tag's answer targets the tag (`put_tag_answered`), and a
//!   holder requires it with the tag;
//! - the REDACTION request whose carrier is a closure change;
//! - the active REDACTION_APPLY of every request that names a closure block version, change,
//!   blob manifest or chunk: a later removal proof, so a receiver can erase its own copies too;
//! - every DISPUTE of a closure landing, and every DISPUTE_RESOLUTION of a closure dispute (its
//!   correction landing follows through its own link);
//! - every CHECK_REQUEST whose subject names a closure change or proposal version, and every
//!   REVIEW whose subject is a closure check request.
//!
//! A foreign entry (kind FOREIGN, repo links) is never in a closure: a link that names one is
//! refused with `object is outside the tag closure`, naming the entry (D-FK58A). An assessment's
//! foreign part (its foreign reach versions and the entries of its foreign tension sides) is no
//! portable link, so an approved foreign tension does not take the foreign log into a tag.
//!
//! Each attachment's own links join the walk (an apply's request and its human landing, with
//! that landing's history), and attachments are taken again until no new key appears: a key is
//! taken once, so the walk ends. No other ref is followed.
//!
//! The answers have no index by target: one pass over the stored answers finds those that
//! target the closure's landings and tags not asked yet, after the other links and attachments
//! reach their fixed point; a pass runs again only when new landings or tags joined. A pass
//! keeps only the answers it attaches, so unrelated answers cost a read and nothing of the
//! closure's bounds. (An index of answers by target would make each pass a lookup, but it is a
//! new derived table of the index; the closure needs none for its bounds.)
//!
//! A key the receiver claims to hold (`known`) leaves the batch, but the walk goes on through
//! it: a held object does not mean its history or its later attachments are held (a quarantined
//! root's landing, a later removal proof of a held landing). A known key that a record of the
//! batch needs, or that is a removal proof a placeholder of the batch names, is a prerequisite;
//! one no record of the batch needs is not. The take verifies every prerequisite again; a claim
//! is no authorization. A known key the source does not hold is not walked.
//!
//! The walk charges to the upload's bounds (p-VCW8D) only what the upload holds; see
//! [`WalkBounds`]. A known record, and every edge it carries, charges nothing, so an incremental
//! upload past a long held history is bounded by what it sends.
//!
//! # Carried removals
//!
//! A carried record (kind REDACTION_CARRIED, D-0VG72) is never sent, and it is no removal proof.
//! A tag whose walk reaches an object that a carried span names, while no validated apply of
//! this store before the end covers that span (a held payload, or zeros only the carried record
//! explains), is refused with E_REDACTED (`StreamError::carried_content`), with the fix of the
//! store's mode. Other tags export as before; once an apply covers every such span, the tag
//! exports with that apply as its placeholders' proof.
//!
//! # Canon and view histories (sync stream format 4, D-KE83X)
//!
//! [`history_closure_before`] walks the same way from another root. A canon history starts at a
//! LANDING, and its walk also attaches each TAG that names a closure landing, with that tag's
//! answers and signatures (one pass over the stored tags, as for the answers). A view history
//! starts at a VIEW_OP: the op chain and what the ops name (changes, a `Create` or `Fork` base,
//! a `Rebase` landing, a `Fork`'s source op) are its forward links. Replay sources
//! (`links.replayed_from`, `rebased_from`) are links, so they travel too.
//!
//! An export leaves out a record only when the receiver holds it: a key of `known`, or a record
//! in the link closure of the `base` the caller names (the last hub tip or view head). The base's
//! link closure follows forward links only, so an attachment of a record below the base (a later
//! signature, answer or removal proof) still travels unless a known key names it. Each emitted
//! record keeps its original raw encoding.
//!
//! # One walk of a pull with a base (D-5Y276)
//!
//! The batch is the full walk's: [`full_closure_for_test`] keeps that walk (the base's link
//! closure, then a walk from the root through every held key) as the tests' oracle. The walk of
//! [`prepared_history_closure_before`] finds the same batch in one walk from the root:
//!
//! - (a) It keeps every record's links, held or not. Once its forward links reach their fixed
//!   point, the held keys are `known` and the base's link closure over the walk's own graph,
//!   with the same rules (forward links only; a dropped record's links are no part of it; each
//!   held landing with its delta). The attachments follow as above, with each held landing's
//!   delta left out. The records that are not held are charged to [`WalkBounds`] after the walk,
//!   in the order it read them; the keys it meets are bounded by the upload's bound and
//!   [`MAX_RECORDS`] more for the base's closure. A base the forward links do not reach has its
//!   link closure walked apart.
//! - (d) In a canon pull it does not go into held payload. When the root is on canon's chain
//!   (a change it carries has it as its `LANDED` landing) and the base is on the root's `prev`
//!   chain, the base and its `prev` chain are held landings of canon's chain: their changes,
//!   policy blocks, state maps and deltas, and the changes of the proposal versions they name,
//!   are held and not read, and neither is what those hold. The spine, each proposal version and
//!   every attachment that targets a landing, a tag, a dispute or a proposal version are walked
//!   as above, since a held key still does not mean that its later attachments are held. An
//!   attachment that names a change of that payload is found by the index (O2): a change is in
//!   it when its `LANDED` landing is one of those landings, and a block version when one of its
//!   producers is: a check request of such a change (and its reviews) joins in the check
//!   request pass, and the removal request whose carrier it is in one pass over the requests.
//!   A record the walk reaches from outside that payload is held by the same test. Assessments
//!   and plans are walked below a held landing, since they place proposals and their
//!   attachments, which that test cannot place. A held landing whose proposal history (any
//!   version, a superseded one too) holds a change with no `LANDED` landing on that chain has
//!   its payload walked in full, as an off-chain landing's is.
//!
//!   The walk goes into all payload when an exact answer needs it: in a view history; when the
//!   store may mask a frame or holds a removal apply (an apply can name a blob manifest or a
//!   chunk, which no index places), an alternative set (which can name a landing), a carried
//!   span no apply covers, or only part of its history; when the root carries no change; and,
//!   after a walk, when a record that is not held is an intent, a blob manifest or a chunk,
//!   which the skipped payload could hold too.
//!
//! # A pull with a cursor (D-5Y276 (b), D-FAPGJ)
//!
//! A source gives each pull's reply the opaque cursor of its log end ([`pull_cursor`]): the hub
//! repo's id, the digest of the store's FORMAT manifest, the end and the hash of the batch
//! marker before it. The receiver sends it with its next pull once that pull completed, and
//! [`prepared_history_closure_since`] trusts it only when the repo and the digest match, the
//! end is a frame boundary inside the sealed log whose marker still has that hash, and a scan
//! of the log from the end finds no removal apply, no carried record and no ref change that
//! moves canon off its chain. The first use of a store feature after the end changes the
//! digest too, so it refuses the cursor once.
//!
//! With a trusted cursor, a canon pull whose held landings (d) can skip walks from the root
//! down to the first held landing only (the cursor walk): it does not go into a held landing, a
//! change landed on one, the block versions such a change produces, or a held landing's delta,
//! proposal version or state map. The later attachments of what the receiver holds come from
//! the scan: each answer, signature, sealed plan, tag, dispute, resolution, check request,
//! review and removal request first written after the end joins when its target is in the
//! closure (a held landing of the spine counts), as the passes would take it. The passes over
//! all records of a kind run only once the walk reaches a record from before the end that they
//! can attach to. An attachment whose target the walk cannot place (a held record that no held
//! landing places, such as a superseded proposal version) leaves the decision to the one walk.
//! A record from before the end that the walk reaches and the receiver holds still leaves the
//! batch through `known`; otherwise it travels as a key the receiver already holds.
//!
//! The header of a format-4 batch lists only the features that the emitted records need
//! (`format::required_features`), so a push raises the receiver's minimum rdy only when the
//! pushed records need it.
//!
//! # The order
//!
//! Depth-first postorder over the batch's records, with each record's needed keys in `ObjectKey`
//! order: from the root first, then from each record not yet placed, in key order. Every record
//! follows what it needs of the batch; a removed object follows its residue; an apply may follow
//! what it removes (the later proof: a placeholder's apply is a reference, never an order). The
//! order depends on the set of records only, never on the order they were found or stored.
use crate::error::StoreError;
use crate::index::IndexRead;
use crate::kinds;
use crate::object_refs::{ObjectKey, ObjectRef};
use crate::segment::{HEADER as FRAME_HEADER, Location};
use crate::store::StoreReader;
use crate::stream_error::{
    LIMIT_GRAPH_EDGES, LIMIT_HISTORY_DEPTH, LIMIT_OBJECT_RECORDS, LIMIT_PREREQUISITES,
    LIMIT_TOTAL_BYTES, Reason, StreamError,
};
use crate::sync_proof::ObjectSource;
use crate::sync_stream::{
    HEADER_FIXED, KEY_LEN, MAGIC, MAX_EDGES, MAX_HISTORY_DEPTH, MAX_PREREQUISITES, MAX_RECORDS,
    MAX_STREAM_BYTES, StreamHeader, StreamPurpose, StreamRecord, StreamTotals, StreamWriter,
    TRAILER_LEN, depth_of,
};
use rdy_model::{Answer, AnswerAct, Hash, LandingRecord, RepoId, Tag};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;

/// The end of every log: a closure read with it sees everything the reader's index holds.
pub const END_OF_LOG: Location = Location {
    segment: u32::MAX,
    offset: u64::MAX,
};

/// A tag's closure as one batch: its records in dependency order and its prerequisites, the
/// keys its records need that it does not hold (with the root TAG when it does not hold it), in
/// `ObjectKey` order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closure {
    pub records: Vec<ObjectKey>,
    pub prerequisites: Vec<ObjectKey>,
}

/// A canon or view history's closure as one batch (D-KE83X): its records in dependency order,
/// its prerequisites (with the root when the batch does not hold it), and the features its
/// records need, which a format-4 header lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryClosure {
    pub records: Vec<ObjectKey>,
    pub prerequisites: Vec<ObjectKey>,
    pub features: crate::format::StoreFeatures,
}

/// A canon or view history's closure ([`HistoryClosure`]) with what its walk already found of
/// each record it emits, so a sender need not read the records again to plan its batches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedClosure {
    pub history: HistoryClosure,
    /// One per record of `history.records`, in that order.
    pub records: Vec<ClosureRecord>,
}

/// What the walk found of one emitted record: its frame's bytes in a batch (the frame header
/// and the payload), the keys it needs (its links after kind resolution, sorted, no repeats) and
/// the removal proof a placeholder names (a reference that keeps no order).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosureRecord {
    pub key: ObjectKey,
    pub frame_len: u64,
    pub refs: Vec<ObjectKey>,
    pub proof: Option<ObjectKey>,
}

/// What [`batch_of`] returns: the records in dependency order, the prerequisites, the features
/// the records need and the walk's facts of each record, in the records' order.
struct Batch {
    records: Vec<ObjectKey>,
    prerequisites: Vec<ObjectKey>,
    features: crate::format::StoreFeatures,
    facts: Vec<ClosureRecord>,
}

/// The bounds the walk of a closure charges, as one upload holds them (p-VCW8D: "One batch, and
/// one upload, hold at most ... 1,000,000 object records and 1,000,000 dependency edges").
///
/// The walk charges only what the upload holds (TASK-2329):
///
/// - a record is charged to `records` when it is emitted: found by the walk and not in `known`.
///   A known record is walked through but charges nothing;
/// - an edge is charged to `edges` when an emitted record carries it: each distinct link of an
///   emitted record (after kind resolution) and the removal proof it names, whatever the target.
///   An edge from an emitted record to a known record (or to a known key the source does not
///   hold) is a dependency edge the upload holds, so it is charged; the receiver counts it too.
///   An edge that a known record carries is not charged, even when its target is emitted: the
///   upload does not hold it.
///
/// The dependency chain bound ([`MAX_HISTORY_DEPTH`]) is not a field: [`dependency_order`] runs
/// over the emitted records only (a link to a known key is no step of the order), so it already
/// charges only the chain the upload holds. With nothing known, every record and edge the walk
/// finds is charged, as for a full export.
///
/// A known record keeps only its key once the walk has reached its links (its links and proof
/// are released), so the walk's memory stays within these bounds and the size of `known`.
///
/// The receiver's take also checks the holder's capacity, so an upload this walk accepts can
/// still be refused by a full holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalkBounds {
    /// The most emitted records.
    pub records: u64,
    /// The most dependency edges the emitted records carry, summed.
    pub edges: u64,
}

impl WalkBounds {
    /// One upload's bounds: [`MAX_RECORDS`] records and [`MAX_EDGES`] edges.
    pub const UPLOAD: WalkBounds = WalkBounds {
        records: MAX_RECORDS,
        edges: MAX_EDGES,
    };
}

/// The closure of the TAG `tag` that `reader` holds, less the keys in `known`.
pub fn closure(
    reader: &StoreReader,
    tag: Hash,
    known: &BTreeSet<ObjectKey>,
) -> Result<Closure, StreamError> {
    closure_before(reader, tag, known, END_OF_LOG)
}

/// [`closure`] as the log stood at `end` (a read state's captured end): an object, signature,
/// answer, request or apply whose frame lies at or after `end` is not held.
pub fn closure_before(
    reader: &StoreReader,
    tag: Hash,
    known: &BTreeSet<ObjectKey>,
    end: Location,
) -> Result<Closure, StreamError> {
    closure_within(reader, tag, known, end, WalkBounds::UPLOAD)
}

/// [`closure_before`] with the walk's record and edge bounds `bounds` (see [`WalkBounds`]); the
/// product passes [`WalkBounds::UPLOAD`]. A refusal keeps the bound's text of [`MAX_RECORDS`] or
/// [`MAX_EDGES`], whatever `bounds` holds.
pub fn closure_within(
    reader: &StoreReader,
    tag: Hash,
    known: &BTreeSet<ObjectKey>,
    end: Location,
    bounds: WalkBounds,
) -> Result<Closure, StreamError> {
    let root = ObjectKey {
        kind: kinds::TAG,
        hash: tag,
    };
    let source = WalkSource::new(reader, end)?;
    let b = batch_of(source, StreamPurpose::TagHistory, root, &[], known, bounds)?;
    Ok(Closure {
        records: b.records,
        prerequisites: b.prerequisites,
    })
}

/// The closure of a canon history (`purpose` canon_history, `root` a LANDING) or a view history
/// (view_history, `root` a VIEW_OP) that `reader` holds as the log stood at `end`, less the
/// keys of `known` and of the link closure of `base` (a LANDING for a canon history, a VIEW_OP
/// for a view history; each landing of it with its one snapshot delta, which a receiver of the
/// landing holds), within one upload's bounds. Later attachments of those records still
/// travel. A tag history or link delivery purpose is
/// E_STREAM_PURPOSE; a root or base that the store does not hold before `end` is
/// E_UNRESOLVED_REF.
pub fn history_closure_before(
    reader: &StoreReader,
    purpose: StreamPurpose,
    root: Hash,
    known: &BTreeSet<ObjectKey>,
    base: Option<Hash>,
    end: Location,
) -> Result<HistoryClosure, StreamError> {
    prepared_history_closure_before(reader, purpose, root, known, base, end).map(|p| p.history)
}

/// [`history_closure_before`] with the walk's facts of each emitted record ([`ClosureRecord`]),
/// from the same walk and with the same refusals. The walk reads the index in one read
/// transaction, from the root's check to its return, base and attachments included.
pub fn prepared_history_closure_before(
    reader: &StoreReader,
    purpose: StreamPurpose,
    root: Hash,
    known: &BTreeSet<ObjectKey>,
    base: Option<Hash>,
    end: Location,
) -> Result<PreparedClosure, StreamError> {
    let _walk = crate::phase::enter("walk");
    walk_checked(reader, purpose, root, known, base, end)
}

/// The opaque pull cursor of a source's log at `end` (D-5Y276 (b), D-FAPGJ): the hub repo's
/// id, the digest of the store's FORMAT manifest, `end` and the hash of the last sealed frame
/// before it. A source gives it with a pull's reply; the receiver keeps it per remote, outside
/// its store, and sends it with its next pull once this one completed (its batch was taken).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PullCursor {
    /// The hub repo's id.
    pub repo: RepoId,
    /// The digest of the store's FORMAT manifest (its `FORMAT` text and manifest JSON): an
    /// upgrade moves it.
    pub format: Hash,
    /// The source's log end at the receiver's last complete pull.
    pub end: Location,
    /// The hash of the last sealed frame before `end`: the batch marker that ends there.
    /// All zero when no marker ends there, which no source trusts.
    pub frame: Hash,
}

impl PullCursor {
    /// The encoding's first byte.
    const VERSION: u8 = 1;
    /// The encoding's length: the version, the repo id, the digest, the end and the hash.
    const LEN: usize = 1 + 16 + 32 + 4 + 8 + 32;

    /// The cursor's bytes: the version, the repo id, the digest, the end's segment and offset
    /// (little endian) and the frame hash.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::LEN);
        out.push(Self::VERSION);
        out.extend_from_slice(&self.repo.0);
        out.extend_from_slice(&self.format.0);
        out.extend_from_slice(&self.end.segment.to_le_bytes());
        out.extend_from_slice(&self.end.offset.to_le_bytes());
        out.extend_from_slice(&self.frame.0);
        out
    }

    /// The cursor `bytes` encode; None for any other bytes (a malformed cursor walks in full).
    pub fn decode(bytes: &[u8]) -> Option<PullCursor> {
        if bytes.len() != Self::LEN || bytes[0] != Self::VERSION {
            return None;
        }
        let (repo, rest) = bytes[1..].split_at(16);
        let (format, rest) = rest.split_at(32);
        let (segment, rest) = rest.split_at(4);
        let (offset, frame) = rest.split_at(8);
        Some(PullCursor {
            repo: RepoId(repo.try_into().ok()?),
            format: Hash(format.try_into().ok()?),
            end: Location {
                segment: u32::from_le_bytes(segment.try_into().ok()?),
                offset: u64::from_le_bytes(offset.try_into().ok()?),
            },
            frame: Hash(frame.try_into().ok()?),
        })
    }
}

/// The digest of a store's FORMAT manifest: its `FORMAT` text and its manifest's canonical
/// JSON, which a store upgrade changes.
fn format_digest(features: &crate::format::StoreFeatures) -> Hash {
    let mut bytes = crate::format::format_file_text().into_bytes();
    bytes.extend_from_slice(&features.to_json());
    Hash::of(&bytes)
}

/// The cursor of a pull from `reader` that ends at `end`, for hub repo `repo` ([`PullCursor`]),
/// encoded. `end` is the read state's captured end (a [`END_OF_LOG`] end is the reader's
/// indexed end). A store whose features cannot be read is refused as a walk refuses it.
pub fn pull_cursor(
    reader: &StoreReader,
    repo: RepoId,
    end: Location,
) -> Result<Vec<u8>, StreamError> {
    let end = sealed_end(reader, end).map_err(|e| store_error(e, None))?;
    let features = reader.store_features().map_err(|e| store_error(e, None))?;
    let frame = marker_before(reader, end).unwrap_or(Hash([0; 32]));
    Ok(PullCursor {
        repo,
        format: format_digest(&features),
        end,
        frame,
    }
    .encode())
}

/// `end`, or the reader's indexed end when that is earlier (an [`END_OF_LOG`] end).
fn sealed_end(reader: &StoreReader, end: Location) -> Result<Location, StoreError> {
    Ok(end.min(reader.indexed_upto()?))
}

/// The hash of the batch marker that ends exactly at `end` in the reader's live segments, read
/// and hash-checked; None when no marker ends there (an end inside a frame, at a segment's
/// start, or past its file).
fn marker_before(reader: &StoreReader, end: Location) -> Option<Hash> {
    use crate::dedup::SegmentFiles;
    let segments: &crate::segment::SegmentReader = reader.segments();
    let tail = end.offset.min(FRAME_HEADER + crate::segment::MARKER_MAX);
    if tail < FRAME_HEADER {
        return None;
    }
    let mut buf = vec![0u8; tail as usize];
    segments
        .read_at(end.segment, &mut buf, end.offset - tail)
        .ok()?;
    let header = FRAME_HEADER as usize;
    for pos in 0..=buf.len() - header {
        let rest = &buf[pos..];
        let len = u32::from_le_bytes(rest[0..4].try_into().ok()?) as usize;
        if rest[4] != kinds::BATCH_COMMIT || header + len != rest.len() {
            continue;
        }
        let at = Location {
            segment: end.segment,
            offset: end.offset - rest.len() as u64,
        };
        // the frame read through the span map, its hash checked
        if let Ok((kinds::BATCH_COMMIT, hash, payload)) = segments.read_hashed(at)
            && FRAME_HEADER + payload.len() as u64 == rest.len() as u64
        {
            return Some(hash);
        }
    }
    None
}

/// [`prepared_history_closure_before`] for a pull with `cursor`, the opaque cursor of the
/// receiver's last complete pull from this source ([`pull_cursor`], D-5Y276 (b), D-FAPGJ).
///
/// With a trusted cursor and a canon pull whose held landings the one walk can skip (its (d)),
/// the walk goes from the root down to the first held landing only, and finds every later
/// attachment of what the receiver holds by one scan of the log from the cursor's end to `end`:
/// a record whose first frame lies before the cursor's end and that the walk does not reach
/// from the root is held. The batch is the full walk's whenever the receiver holds what its
/// last complete pull carried and the link closure of `base`.
///
/// The source trusts the cursor only when its repo is the reader's, its FORMAT digest is the
/// store's, its end is a frame boundary inside the sealed log (a batch marker of that hash ends
/// there, at or before `end`), and the scan from its end finds no removal apply, no carried
/// record and no ref change that moves canon off its chain (a `replaced/` mark, or a `canon`
/// value whose chain does not hold the one before it). A compaction keeps it: it moves no frame
/// and changes no hash. Any other cursor (absent, malformed or not trusted) gives the one walk's
/// batch and reads. A cursor is never an authorization: the receiver's checks still run.
pub fn prepared_history_closure_since(
    reader: &StoreReader,
    purpose: StreamPurpose,
    root: Hash,
    known: &BTreeSet<ObjectKey>,
    base: Option<Hash>,
    cursor: Option<&[u8]>,
    end: Location,
) -> Result<PreparedClosure, StreamError> {
    let _walk = crate::phase::enter("walk");
    let scan = match cursor {
        Some(c) if purpose == StreamPurpose::CanonHistory && base.is_some() => {
            crate::phase::time("walk.cursor", || trusted_scan(reader, c, end))
        }
        _ => None,
    };
    match scan {
        Some(scan) => one_walk(reader, purpose, root, known, base, end, Some(scan)),
        None => walk_checked(reader, purpose, root, known, base, end),
    }
}

/// What the scan of a trusted cursor found: the cursor's end, and each record of an attachment
/// kind whose first frame lies at or after it.
#[derive(Clone, Debug)]
struct CursorScan {
    after: Location,
    candidates: Vec<ObjectKey>,
}

/// The kinds a later attachment of a held record can have ([`Walk::attachments`] and the
/// passes): the scan keeps each record of these whose first frame lies after the cursor's end.
const ATTACHMENT_KINDS: [u8; 9] = [
    kinds::ANSWER,
    kinds::SIGNATURE,
    kinds::PLAN,
    kinds::TAG,
    kinds::DISPUTE,
    kinds::DISPUTE_RESOLUTION,
    kinds::CHECK_REQUEST,
    kinds::REVIEW,
    kinds::REDACTION,
];

/// The scan from the end of `cursor` to `end`, when the source trusts the cursor (see
/// [`prepared_history_closure_since`]); None when it does not. It reads frames and the index
/// only, and no record a walk counts: a cursor it refuses costs the one walk no read. A frame
/// that does not read (a removed payload among them) refuses the cursor too.
fn trusted_scan(reader: &StoreReader, cursor: &[u8], end: Location) -> Option<CursorScan> {
    let c = PullCursor::decode(cursor)?;
    if reader.repo_id().ok()? != Some(c.repo) {
        return None;
    }
    let features = reader.store_features().ok()?;
    if format_digest(&features) != c.format {
        return None;
    }
    let end = sealed_end(reader, end).ok()?;
    if c.end > end || c.frame == Hash([0; 32]) || marker_before(reader, c.end)? != c.frame {
        return None;
    }
    let read = reader.read_for_closure().ok()?;
    let mut candidates: Vec<ObjectKey> = Vec::new();
    let mut canon: Vec<Hash> = Vec::new();
    let stop = || StoreError::Refused("the cursor is not trusted".into());
    let segments: &crate::segment::SegmentReader = reader.segments();
    let walked = segments.for_each_from(c.end, end, |loc, raw, hash, payload, _| {
        let kind = crate::codec::logical_kind(raw);
        match kind {
            // a history removal, or carried records of a load
            kinds::REDACTION_APPLY | kinds::REDACTION_CARRIED => return Err(stop()),
            kinds::REF_UPDATE => {
                let r: kinds::RefUpdate = crate::store::decode(payload)?;
                if let Some(rest) = r.name.strip_prefix(crate::hub_canon::REPLACED_REF) {
                    // a landing that left canon's chain: a force move
                    let mark = crate::hub_canon::Replaced::decode(&r.value).map_err(|_| stop())?;
                    if mark.kind == crate::hub_canon::ReplacedKind::Landing || rest.is_empty() {
                        return Err(stop());
                    }
                } else if r.name == crate::hub_canon::CANON_REF {
                    canon.push(crate::index::hash_from(&r.value, "canon")?);
                }
            }
            k if ATTACHMENT_KINDS.contains(&k) => {
                if read.typed(kind, &hash)? == Some(loc) {
                    candidates.push(ObjectKey { kind, hash });
                }
            }
            _ => {}
        }
        Ok::<(), StoreError>(())
    });
    if walked.is_err() {
        return None;
    }
    // each canon value after the cursor holds the one before it on its chain
    for pair in canon.windows(2) {
        if !on_chain(reader, &read, pair[1], pair[0]) {
            return None;
        }
    }
    Some(CursorScan {
        after: c.end,
        candidates,
    })
}

/// Whether the `prev` chain of landing `tip` holds landing `old` (or `tip` is `old`), read from
/// the index's landings with no read a walk counts. A chain that does not read is not.
fn on_chain(reader: &StoreReader, read: &IndexRead, tip: Hash, old: Hash) -> bool {
    let mut at = Some(tip);
    let mut steps = 0u64;
    while let Some(h) = at {
        if h == old {
            return true;
        }
        steps += 1;
        if steps > MAX_RECORDS {
            return false;
        }
        let Ok(Some(loc)) = read.typed(kinds::LANDING, &h) else {
            return false;
        };
        let Ok((raw, payload)) = reader.get_kind_raw_in(read, kinds::LANDING, &h, loc) else {
            return false;
        };
        let Ok(landing) = crate::codec::decode_bounded::<LandingRecord>(raw, &payload) else {
            return false;
        };
        at = landing.prev;
    }
    false
}

thread_local! {
    /// The walks of this thread that took a trusted cursor, while a test counts them.
    static CURSOR_WALKS: Cell<Option<u64>> = const { Cell::new(None) };
}

/// For tests (r6704): runs `f` and returns what it returns with how many history walks on this
/// thread took the cursor walk to its end ([`prepared_history_closure_since`]).
#[doc(hidden)]
pub fn count_cursor_walks_for_tests<R>(f: impl FnOnce() -> R) -> (R, u64) {
    let was = CURSOR_WALKS.replace(Some(0));
    let out = f();
    let counted = CURSOR_WALKS.replace(was).unwrap_or(0);
    (out, counted)
}

/// The walk of [`prepared_history_closure_before`], with the full-walk oracle of the tests.
fn walk_checked(
    reader: &StoreReader,
    purpose: StreamPurpose,
    root: Hash,
    known: &BTreeSet<ObjectKey>,
    base: Option<Hash>,
    end: Location,
) -> Result<PreparedClosure, StreamError> {
    if !ORACLE.get() {
        return one_walk(reader, purpose, root, known, base, end, None);
    }
    // the oracle of the tests (r6604): the full walk gives the same batch, or the same refusal
    let one = one_walk(reader, purpose, root, known, base, end, None);
    let full = full_closure_for_test(reader, purpose, root, known, base, end);
    match (&one, &full) {
        (Ok(a), Ok(b)) => assert_eq!(a, b, "the one walk and the full walk differ"),
        (Err(a), Err(b)) => assert_eq!(
            (a.code, &a.message),
            (b.code, &b.message),
            "the one walk and the full walk refuse differently"
        ),
        (a, b) => panic!("the one walk gives {a:?} and the full walk {b:?}"),
    }
    one
}

thread_local! {
    /// Whether this thread's history walks also run the full walk and require the same result.
    static ORACLE: Cell<bool> = const { Cell::new(false) };
    /// The records this thread's walks read, by kind, while a test counts them.
    static READS: RefCell<Option<BTreeMap<u8, u64>>> = const { RefCell::new(None) };
}

/// For tests (r6604): runs `f` with the full-walk oracle on for this thread. Each
/// [`prepared_history_closure_before`] (and [`history_closure_before`]) that `f` makes also runs
/// [`full_closure_for_test`] and panics unless both give the same batch, prerequisites and
/// features, or the same refusal code and text.
#[doc(hidden)]
pub fn with_full_walk_oracle_for_tests<R>(f: impl FnOnce() -> R) -> R {
    let was = ORACLE.replace(true);
    let out = f();
    ORACLE.set(was);
    out
}

/// For tests (r6604): runs `f` and returns what it returns with the records the closure walks
/// on this thread read while it ran, by kind (each read of a stored record or its dropped
/// identity, the attachment passes' reads included).
#[doc(hidden)]
pub fn count_walk_reads_for_tests<R>(f: impl FnOnce() -> R) -> (R, BTreeMap<u8, u64>) {
    let was = READS.replace(Some(BTreeMap::new()));
    let out = f();
    let counted = READS.replace(was).unwrap_or_default();
    (out, counted)
}

/// Notes a read of a record of `kind` while a test counts them.
fn count_read(kind: u8) {
    READS.with_borrow_mut(|r| {
        if let Some(r) = r {
            *r.entry(kind).or_insert(0) += 1;
        }
    });
}

/// The full walk of [`prepared_history_closure_before`], as it was before the one walk (kept
/// one release as the tests' oracle): the link closure of `base` first, then a walk from the
/// root through every held key. The same checks, refusals and result.
#[doc(hidden)]
pub fn full_closure_for_test(
    reader: &StoreReader,
    purpose: StreamPurpose,
    root: Hash,
    known: &BTreeSet<ObjectKey>,
    base: Option<Hash>,
    end: Location,
) -> Result<PreparedClosure, StreamError> {
    let root = history_root(purpose, root)?;
    let source = WalkSource::new(reader, end)?;
    if !source.holds(root.kind, &root.hash)? {
        return Err(StreamError::unresolved(0, 0, root));
    }
    let base = base.map(|hash| ObjectKey {
        kind: purpose.root_kind(),
        hash,
    });
    full_walk(source, purpose, root, known, base)
}

/// The root key of a canon or view history; another purpose is E_STREAM_PURPOSE.
fn history_root(purpose: StreamPurpose, root: Hash) -> Result<ObjectKey, StreamError> {
    if !matches!(
        purpose,
        StreamPurpose::CanonHistory | StreamPurpose::ViewHistory
    ) {
        return Err(StreamError::purpose_for(
            None,
            0,
            purpose.byte(),
            StreamPurpose::CanonHistory.name(),
        ));
    }
    Ok(ObjectKey {
        kind: purpose.root_kind(),
        hash: root,
    })
}

/// The full walk from a held root: `base`'s link closure joins `known`, then the walk from the
/// root goes through every key, held or not.
fn full_walk(
    mut source: WalkSource,
    purpose: StreamPurpose,
    root: ObjectKey,
    known: &BTreeSet<ObjectKey>,
    base: Option<ObjectKey>,
) -> Result<PreparedClosure, StreamError> {
    let mut held: BTreeSet<ObjectKey> = known.clone();
    if let Some(base) = base {
        crate::phase::time("walk.held", || link_closure(&mut source, base, &mut held))?;
    }
    let b = batch_of(source, purpose, root, &[], &held, WalkBounds::UPLOAD)?;
    Ok(prepared(b))
}

fn prepared(b: Batch) -> PreparedClosure {
    PreparedClosure {
        history: HistoryClosure {
            records: b.records,
            prerequisites: b.prerequisites,
            features: b.features,
        },
        records: b.facts,
    }
}

/// [`prepared_history_closure_before`] by the one walk (D-5Y276 (a) and (d)); see the module
/// docs.
fn one_walk(
    reader: &StoreReader,
    purpose: StreamPurpose,
    root: Hash,
    known: &BTreeSet<ObjectKey>,
    base: Option<Hash>,
    end: Location,
    cursor: Option<CursorScan>,
) -> Result<PreparedClosure, StreamError> {
    let root = history_root(purpose, root)?;
    let mut source = WalkSource::new(reader, end)?;
    if !source.holds(root.kind, &root.hash)? {
        return Err(StreamError::unresolved(0, 0, root));
    }
    // with no base the held keys are `known`: one walk already
    let Some(base) = base else {
        return full_walk(source, purpose, root, known, None);
    };
    let base = ObjectKey {
        kind: purpose.root_kind(),
        hash: base,
    };
    if !source.holds(base.kind, &base.hash)? {
        return Err(StreamError::unresolved(0, 0, base));
    }
    let spine = crate::phase::time("walk.spine", || {
        held_spine(&mut source, purpose, root, base)
    })?;
    let skipping = !spine.landings.is_empty();
    // a trusted cursor: the walk stops at the held landings (D-5Y276 (b))
    if let Some(scan) = cursor
        && skipping
    {
        let one = OneWalk::since(base, spine.clone(), scan)?;
        let (back, out) = one_walk_from(source, purpose, root, known, one)?;
        if let OneOutcome::Done(b) = out {
            CURSOR_WALKS.set(CURSOR_WALKS.get().map(|n| n + 1));
            return Ok(prepared(*b));
        }
        // a later attachment the scan cannot place: the one walk decides
        source = back;
    }
    let mut one = OneWalk::new(base, spine);
    let (source, out) = one_walk_from(source, purpose, root, known, one)?;
    let (source, out) = match out {
        // what the held payload holds cannot be told without its walk: walk it in full
        OneOutcome::Undecided if skipping => {
            one = OneWalk::new(base, HeldSpine::default());
            one_walk_from(source, purpose, root, known, one)?
        }
        out => (source, out),
    };
    match out {
        OneOutcome::Done(b) => Ok(prepared(*b)),
        // the base is not in the walk's own graph: its link closure is walked apart
        OneOutcome::Unreached | OneOutcome::Undecided => {
            full_walk(source, purpose, root, known, Some(base))
        }
    }
}

/// [`history_closure_before`] with no base, for a batch of chosen records: every key of the
/// history that `known` holds is walked through and left out, and each key of `deltas` (the
/// snapshot deltas the batch must hold) is reached as a record though the walk does not attach
/// the delta of a landing it leaves out. A delta whose landing or base delta the batch omits
/// names it as a prerequisite. The caller has checked that each key of `deltas` belongs to the
/// history; a key the store does not hold is E_UNRESOLVED_REF.
pub fn history_closure_named_before(
    reader: &StoreReader,
    purpose: StreamPurpose,
    root: Hash,
    known: &BTreeSet<ObjectKey>,
    deltas: &[ObjectKey],
    end: Location,
) -> Result<HistoryClosure, StreamError> {
    if !matches!(
        purpose,
        StreamPurpose::CanonHistory | StreamPurpose::ViewHistory
    ) {
        return Err(StreamError::purpose_for(
            None,
            0,
            purpose.byte(),
            StreamPurpose::CanonHistory.name(),
        ));
    }
    let root = ObjectKey {
        kind: purpose.root_kind(),
        hash: root,
    };
    let source = WalkSource::new(reader, end)?;
    if !source.holds(root.kind, &root.hash)? {
        return Err(StreamError::unresolved(0, 0, root));
    }
    let b = batch_of(source, purpose, root, deltas, known, WalkBounds::UPLOAD)?;
    Ok(HistoryClosure {
        records: b.records,
        prerequisites: b.prerequisites,
        features: b.features,
    })
}

/// Adds the link closure of `base` (forward links only, through every record the source holds)
/// to `held`. A link to a key the source does not hold ends there. At most [`MAX_RECORDS`] keys
/// join, else E_LIMIT `1000000 object records`; a kind-None link resolves as the walk's do.
fn link_closure(
    source: &mut WalkSource,
    base: ObjectKey,
    held: &mut BTreeSet<ObjectKey>,
) -> Result<(), StreamError> {
    if !source.holds(base.kind, &base.hash)? {
        return Err(StreamError::unresolved(0, 0, base));
    }
    let features = source
        .reader
        .store_features_in(&source.read)
        .map_err(|e| store_error(e, Some(base)))?;
    let mut seen: HashSet<ObjectKey> = HashSet::new();
    let mut queue = vec![base];
    seen.insert(base);
    while let Some(k) = queue.pop() {
        let Some(record) = source.record(k)? else {
            continue;
        };
        held.insert(k);
        // a landing the receiver holds comes with its one snapshot delta (D-918YB)
        if k.kind == kinds::LANDING
            && let Some(d) = source.snapshot_delta_of(&k.hash)?
        {
            held.insert(ObjectKey {
                kind: kinds::SNAPSHOT_DELTA,
                hash: d,
            });
        }
        let refs = record
            .refs(&features)
            .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(k)))?;
        // a removed record's drop links its residue, part of this store's removal proof, which
        // the receiver of the original need not hold (D-FNRXT): it is not assumed held
        if matches!(record, StreamRecord::Dropped { .. }) {
            continue;
        }
        for r in refs {
            let target = match r.kind {
                Some(kind) => ObjectKey { kind, hash: r.hash },
                None => {
                    let mut found = None;
                    for &kind in crate::sync_stream::sync_kinds() {
                        if source.holds(kind, &r.hash)? {
                            found = Some(ObjectKey { kind, hash: r.hash });
                            break;
                        }
                    }
                    match found {
                        Some(k) => k,
                        None => continue,
                    }
                }
            };
            if seen.contains(&target) {
                continue;
            }
            if seen.len() as u64 >= MAX_RECORDS {
                return Err(StreamError::limit(None, 0, LIMIT_OBJECT_RECORDS));
            }
            seen.try_reserve(1)
                .map_err(|_| StreamError::allocation(None, 0))?;
            seen.insert(target);
            queue.push(target);
        }
    }
    Ok(())
}

/// The batch of the closure from `root` (of `purpose`'s root kind) less `known`: its records in
/// dependency order, its prerequisites, and the features its records need. The byte bound of
/// one batch is checked with the header the purpose writes: the source store's manifest in a tag
/// history, the records' needs in a canon or view history.
fn batch_of(
    source: WalkSource,
    purpose: StreamPurpose,
    root: ObjectKey,
    extra: &[ObjectKey],
    known: &BTreeSet<ObjectKey>,
    bounds: WalkBounds,
) -> Result<Batch, StreamError> {
    let mut roots = vec![root];
    roots.extend_from_slice(extra);
    let w = walk_from(source, purpose, &roots, known, bounds, false, None)?;
    let needs = crate::format::StoreFeatures::of(w.needs);
    assemble(purpose, root, &w.features, needs, w.nodes, known)
}

/// The batch of the records `nodes` holds less `known` ([`batch_of`]), with the features the
/// records need: their dependency order, prerequisites and facts, within the batch's byte
/// bound.
fn assemble(
    purpose: StreamPurpose,
    root: ObjectKey,
    store: &crate::format::StoreFeatures,
    needs: crate::format::StoreFeatures,
    nodes: BTreeMap<ObjectKey, Node>,
    known: &BTreeSet<ObjectKey>,
) -> Result<Batch, StreamError> {
    let _assemble = crate::phase::enter("walk.assemble");
    // the header names the source store's features (sync format 2), or the records' needs
    // (format 4)
    let manifest = if purpose == StreamPurpose::TagHistory {
        store.to_json().len()
    } else {
        needs.to_json().len()
    };
    // the batch: every record found that the receiver does not hold, its links moved out of
    // the walk's nodes (each node's frame length and proof kept beside them)
    let mut children: BTreeMap<ObjectKey, Vec<ObjectKey>> = BTreeMap::new();
    let mut facts: BTreeMap<ObjectKey, (u64, Option<ObjectKey>)> = BTreeMap::new();
    for (k, n) in nodes {
        if known.contains(&k) {
            continue;
        }
        facts.insert(k, (n.len, n.proof));
        children.insert(k, n.children);
    }
    let records = dependency_order(root, &children)?;
    // the prerequisites: what the batch's records need or name as a proof, and do not hold
    let mut prerequisites: BTreeSet<ObjectKey> = BTreeSet::new();
    let mut body = 0u64;
    for (k, kids) in &children {
        let (len, proof) = &facts[k];
        body += FRAME_HEADER + len;
        for c in kids.iter().chain(proof) {
            if !children.contains_key(c) {
                prerequisites.insert(*c);
                if prerequisites.len() > MAX_PREREQUISITES {
                    return Err(StreamError::limit(None, 0, LIMIT_PREREQUISITES));
                }
            }
        }
    }
    if !children.contains_key(&root) {
        prerequisites.insert(root);
    }
    if prerequisites.len() > MAX_PREREQUISITES {
        return Err(StreamError::limit(None, 0, LIMIT_PREREQUISITES));
    }
    let header = (HEADER_FIXED + manifest + prerequisites.len() * KEY_LEN) as u64;
    let bytes =
        MAGIC.len() as u64 + 4 + FRAME_HEADER + header + body + FRAME_HEADER + TRAILER_LEN as u64;
    if bytes > MAX_STREAM_BYTES {
        return Err(StreamError::limit(None, 0, LIMIT_TOTAL_BYTES));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(records.len())
        .map_err(|_| StreamError::allocation(None, 0))?;
    for k in &records {
        let (len, proof) = facts[k];
        out.push(ClosureRecord {
            key: *k,
            frame_len: FRAME_HEADER + len,
            refs: children.remove(k).unwrap_or_default(),
            proof,
        });
    }
    Ok(Batch {
        records,
        prerequisites: prerequisites.into_iter().collect(),
        features: needs,
        facts: out,
    })
}

/// The landings of the canon histories that start at `roots`, as the walk of
/// [`history_closure_before`] reaches them as the log stood at `end`: through every forward link
/// and every attachment, the tags of each landing and their own links included. fsck reads it to
/// know which landings a fetch of those roots could hold (D-KE83X, D-3RSCW).
///
/// It is the export's walk with three changes: it charges no bounds; it keeps no links, only the
/// keys met; and it leaves out, where an export refuses, a key the store does not hold, a record
/// whose links do not decode, an ambiguous kind-None link, a foreign entry, carried content and
/// a landing with no delta. fsck checks each of those itself. A root the store does not hold
/// reaches nothing.
pub fn history_landings_before(
    reader: &StoreReader,
    roots: &BTreeSet<Hash>,
    end: Location,
) -> Result<BTreeSet<Hash>, StreamError> {
    let roots: BTreeSet<ObjectKey> = roots
        .iter()
        .map(|h| ObjectKey {
            kind: kinds::LANDING,
            hash: *h,
        })
        .collect();
    Ok(history_keys_before(reader, &roots, end)?
        .into_iter()
        .filter(|k| k.kind == kinds::LANDING)
        .map(|k| k.hash)
        .collect())
}

/// Every key that the walk of [`history_landings_before`] meets from `roots` (keys of any kind
/// the store holds), the roots included. A canon move reads it to join the canon history of its
/// held prerequisites with the records it brings (`crate::hub_canon`).
pub(crate) fn history_keys_before(
    reader: &StoreReader,
    roots: &BTreeSet<ObjectKey>,
    end: Location,
) -> Result<BTreeSet<ObjectKey>, StreamError> {
    let known = BTreeSet::new();
    let roots: Vec<ObjectKey> = roots.iter().copied().collect();
    if roots.is_empty() {
        return Ok(BTreeSet::new());
    }
    let unbounded = WalkBounds {
        records: u64::MAX,
        edges: u64::MAX,
    };
    let w = walk_from(
        WalkSource::new(reader, end)?,
        StreamPurpose::CanonHistory,
        &roots,
        &known,
        unbounded,
        true,
        None,
    )?;
    Ok(w.nodes.keys().copied().collect())
}

/// The links that the walk of [`closure_within`] keeps when it ends, summed over the records it
/// found: each record's needed keys and its proof. Only an emitted record keeps them, so this is
/// the edges the emitted records carry. The walk has no bounds. For tests of the walk's memory.
#[doc(hidden)]
pub fn closure_kept_links_for_tests(
    reader: &StoreReader,
    tag: Hash,
    known: &BTreeSet<ObjectKey>,
    end: Location,
) -> Result<u64, StreamError> {
    let unbounded = WalkBounds {
        records: u64::MAX,
        edges: u64::MAX,
    };
    let root = ObjectKey {
        kind: kinds::TAG,
        hash: tag,
    };
    let w = walk(
        WalkSource::new(reader, end)?,
        StreamPurpose::TagHistory,
        root,
        known,
        unbounded,
    )?;
    Ok(w.nodes
        .values()
        .map(|n| n.children.len() as u64 + u64::from(n.proof.is_some()))
        .sum())
}

/// The walk of the closure of `root` (a TAG, LANDING or VIEW_OP, by `purpose`) to its fixed
/// point: every record found, known records included, within `bounds`.
fn walk<'a>(
    source: WalkSource<'a>,
    purpose: StreamPurpose,
    root: ObjectKey,
    known: &'a BTreeSet<ObjectKey>,
    bounds: WalkBounds,
) -> Result<Walk<'a>, StreamError> {
    walk_from(source, purpose, &[root], known, bounds, false, None)
}

/// [`walk`] from every key of `roots` (one at least; the first is the walk's root). A `lenient`
/// walk is [`history_landings_before`]'s: it leaves out what an export refuses and keeps no
/// links. With `one`, it is the one walk of a pull with a base ([`OneWalk`]): it keeps every
/// record's links, charges nothing as it goes, finds the held keys once its forward links reach
/// their fixed point, and stops there when the base is not in its graph.
fn walk_from<'a>(
    source: WalkSource<'a>,
    purpose: StreamPurpose,
    roots: &[ObjectKey],
    known: &'a BTreeSet<ObjectKey>,
    bounds: WalkBounds,
    lenient: bool,
    one: Option<Box<OneWalk>>,
) -> Result<Walk<'a>, StreamError> {
    let root = roots[0];
    // an export's passes are timed ([`crate::phase`]); fsck's read of landings is not
    let pass = |name| (!lenient).then(|| crate::phase::enter(name));
    let features = source
        .reader
        .store_features_in(&source.read)
        .map_err(|e| store_error(e, Some(root)))?;
    let carried = if lenient {
        BTreeMap::new()
    } else {
        let _pass = pass("walk.carried_spans");
        uncovered_carried(&source)?
    };
    let mut w = Walk {
        source,
        deltas: features.has(crate::format::FEATURE_SNAPSHOT_DELTA),
        features,
        purpose,
        root,
        needs: Vec::new(),
        tags_asked: HashSet::new(),
        nodes: BTreeMap::new(),
        seen: HashSet::new(),
        queue: Vec::new(),
        known,
        bounds,
        records: 0,
        met: 0,
        edges: 0,
        asked: HashSet::new(),
        carried,
        lenient,
        one,
    };
    for r in roots {
        // the cursor walk does not go into a held root (a pull from the receiver's own tip)
        if w.cursor_held(*r)? {
            w.skip(*r)?;
            continue;
        }
        w.reach(*r)?;
    }
    loop {
        // forward links and the indexed attachments, to their fixed point
        loop {
            let links = pass("walk.links");
            while let Some(k) = w.queue.pop() {
                w.expand(k)?;
            }
            drop(links);
            // the one walk: the held keys, once the forward links from the root (and so from
            // the base, when the walk reached it) are all in the graph; the cursor walk stops
            // at them instead
            if w.one
                .as_ref()
                .is_some_and(|o| o.held.is_none() && o.cursor.is_none())
            {
                let base = w.one.as_ref().map(|o| o.base).expect("a one walk");
                if !w.nodes.contains_key(&base) {
                    w.one.as_mut().expect("a one walk").unreached = true;
                    return Ok(w);
                }
                let _pass = pass("walk.held");
                let held = w.held_closure()?;
                w.one.as_mut().expect("a one walk").held = Some(held);
            }
            let _pass = pass("walk.attachments");
            let fresh: Vec<ObjectKey> = w
                .nodes
                .iter()
                .filter(|(_, n)| !n.attached)
                .map(|(k, _)| *k)
                .collect();
            if fresh.is_empty() {
                break;
            }
            for k in fresh {
                for a in w.attachments(k)? {
                    w.reach(a)?;
                }
                w.nodes.get_mut(&k).expect("an expanded key").attached = true;
            }
        }
        // the cursor walk runs the passes over all records of a kind only once it reached a
        // record from before the cursor's end that they can attach to
        let passes = w
            .one
            .as_ref()
            .and_then(|o| o.cursor.as_ref())
            .is_none_or(|c| c.passes);
        // the answers of the landings and tags not asked yet: one pass over the answers
        let answers = pass("walk.answers");
        let ask: HashSet<Hash> = if passes {
            w.nodes
                .keys()
                .filter(|k| matches!(k.kind, kinds::LANDING | kinds::TAG))
                .map(|k| k.hash)
                .filter(|h| !w.asked.contains(h))
                .collect()
        } else {
            HashSet::new()
        };
        drop(answers);
        let carried = passes && {
            let _pass = pass("walk.carried");
            w.attach_carried()?
        };
        let tagged = passes && {
            let _pass = pass("walk.tags");
            w.attach_tags()?
        };
        let requested = {
            let _pass = pass("walk.removals");
            w.attach_requests()?
        };
        // the cursor walk's later attachments of held records, from the scan of the log
        // a cursor walk times its scanned attachments; another walk enters no phase for them
        let scanned = {
            let cursor = w.one.as_ref().is_some_and(|o| o.cursor.is_some());
            let _pass = cursor.then(|| pass("walk.scanned"));
            w.attach_scanned()?
        };
        if ask.is_empty() && !carried && !tagged && !requested && !scanned {
            break;
        }
        let _pass = pass("walk.answers");
        w.attach_answers(&ask)?;
        w.asked.extend(ask);
    }
    Ok(w)
}

/// The dependency order of the records `children` maps (each to the keys it needs, in
/// `ObjectKey` order): depth-first postorder from `root` when it is a record, then from each
/// record not yet placed, in key order. Keys outside `children` are prerequisites and are not
/// placed. Iterative; a key on the current path met again is `dependency cycle`, and a chain of
/// more than [`MAX_HISTORY_DEPTH`] records is E_LIMIT.
pub fn dependency_order(
    root: ObjectKey,
    children: &BTreeMap<ObjectKey, Vec<ObjectKey>>,
) -> Result<Vec<ObjectKey>, StreamError> {
    let keys: Vec<ObjectKey> = children.keys().copied().collect();
    let index = |k: &ObjectKey| keys.binary_search(k).ok();
    let kids: Vec<Vec<usize>> = children
        .values()
        .map(|c| c.iter().filter_map(index).collect())
        .collect();
    // 0: not met; 1: on the path; 2: placed
    let mut state = vec![0u8; keys.len()];
    let mut depth = vec![0u64; keys.len()];
    let mut out = Vec::new();
    out.try_reserve_exact(keys.len())
        .map_err(|_| StreamError::allocation(None, 0))?;
    let starts = index(&root).into_iter().chain(0..keys.len());
    for s in starts {
        if state[s] != 0 {
            continue;
        }
        let mut path: Vec<(usize, usize)> = vec![(s, 0)];
        state[s] = 1;
        while let Some((node, next)) = path.last_mut() {
            let node = *node;
            if let Some(&c) = kids[node].get(*next) {
                *next += 1;
                match state[c] {
                    0 => {
                        if path.len() as u64 >= MAX_HISTORY_DEPTH {
                            return Err(StreamError::limit(None, 0, LIMIT_HISTORY_DEPTH));
                        }
                        state[c] = 1;
                        path.push((c, 0));
                    }
                    1 => {
                        return Err(StreamError::bad_record(0, 0, Reason::DependencyCycle)
                            .with_object(Some(keys[c])));
                    }
                    _ => {}
                }
                continue;
            }
            path.pop();
            let n = out.len() as u64 + 1;
            depth[node] = depth_of(n, 0, kids[node].iter().map(|c| depth[*c]))
                .map_err(|e| e.with_object(Some(keys[node])))?;
            state[node] = 2;
            out.push(keys[node]);
        }
    }
    Ok(out)
}

/// Writes `records` (in their order, from `source`) as one batch with `header`, and returns
/// what its trailer states.
pub fn write_batch<W: Write>(
    source: &mut dyn ObjectSource,
    header: &StreamHeader,
    records: &[ObjectKey],
    out: W,
) -> Result<(W, StreamTotals), StreamError> {
    let mut w = crate::phase::time("batch.encode", || StreamWriter::new(out, header))?;
    for k in records {
        let r = crate::phase::time("batch.read", || source.record(*k))?
            .ok_or_else(|| StreamError::unresolved(0, 0, *k))?;
        crate::phase::time("batch.encode", || w.record(&r))?;
    }
    crate::phase::time("batch.encode", || w.finish())
}

/// A store's records as a proof and batch source: each portable object whose first frame lies
/// before `end`, its original bytes, or its dropped identity when an applied removal holds that
/// frame (the original length, the apply and the residue).
pub struct StoreSource<'a> {
    pub reader: &'a StoreReader,
    pub end: Location,
}

impl StoreSource<'_> {
    /// Where the log holds the first frame of `kind` and `hash`, when it lies before `end`.
    fn at(&self, kind: u8, hash: &Hash) -> Result<Option<Location>, StreamError> {
        let key = ObjectKey { kind, hash: *hash };
        Ok(self
            .reader
            .index()
            .typed(kind, hash)
            .map_err(|e| store_error(e, Some(key)))?
            .filter(|l| *l < self.end))
    }

    /// Whether the log holds `kind` and `hash` before `end`.
    pub fn holds(&self, kind: u8, hash: &Hash) -> Result<bool, StreamError> {
        Ok(self.at(kind, hash)?.is_some())
    }
}

impl ObjectSource for StoreSource<'_> {
    /// A closure walk's read of one record, in a read transaction of its own.
    fn record(&mut self, key: ObjectKey) -> Result<Option<StreamRecord>, StreamError> {
        let read = self
            .reader
            .read_for_closure()
            .map_err(|e| store_error(e, Some(key)))?;
        record_in(self.reader, &read, self.end, key)
    }

    /// The index's delta of `landing`, when its frame lies before `end`.
    fn snapshot_delta_of(&mut self, landing: &Hash) -> Result<Option<Hash>, StreamError> {
        let key = ObjectKey {
            kind: kinds::LANDING,
            hash: *landing,
        };
        Ok(self
            .reader
            .snapshot_delta_of(landing)
            .map_err(|e| store_error(e, Some(key)))?
            .filter(|(_, at)| *at < self.end)
            .map(|(h, _)| h))
    }
}

/// A closure walk's source: [`StoreSource`]'s records, read through the one index read
/// transaction the walk owns from its root check to its return.
struct WalkSource<'a> {
    reader: &'a StoreReader,
    end: Location,
    read: IndexRead,
}

impl<'a> WalkSource<'a> {
    fn new(reader: &'a StoreReader, end: Location) -> Result<WalkSource<'a>, StreamError> {
        let read = reader
            .read_for_closure()
            .map_err(|e| store_error(e, None))?;
        Ok(WalkSource { reader, end, read })
    }

    /// Where the log holds the first frame of `kind` and `hash`, when it lies before `end`.
    fn at(&self, kind: u8, hash: &Hash) -> Result<Option<Location>, StreamError> {
        at_in(&self.read, self.end, kind, hash)
    }

    /// Whether the log holds `kind` and `hash` before `end`.
    fn holds(&self, kind: u8, hash: &Hash) -> Result<bool, StreamError> {
        Ok(self.at(kind, hash)?.is_some())
    }

    /// The stored payload of the object of `kind` and `hash` ([`StoreReader::get_kind_raw`]),
    /// wherever its frame lies.
    fn kind_raw(&self, kind: u8, hash: &Hash) -> Result<(u8, Vec<u8>), StoreError> {
        let loc = self
            .read
            .typed(kind, hash)?
            .ok_or(StoreError::NotFound(*hash))?;
        self.reader.get_kind_raw_in(&self.read, kind, hash, loc)
    }
}

impl ObjectSource for WalkSource<'_> {
    fn record(&mut self, key: ObjectKey) -> Result<Option<StreamRecord>, StreamError> {
        record_in(self.reader, &self.read, self.end, key)
    }

    /// The index's delta of `landing`, when its frame lies before `end`.
    fn snapshot_delta_of(&mut self, landing: &Hash) -> Result<Option<Hash>, StreamError> {
        let key = ObjectKey {
            kind: kinds::LANDING,
            hash: *landing,
        };
        Ok(self
            .read
            .snapshot_delta(landing)
            .map_err(|e| store_error(e, Some(key)))?
            .filter(|(_, at)| *at < self.end)
            .map(|(h, _)| h))
    }
}

/// Where `read` places the first frame of `kind` and `hash`, when it lies before `end`.
fn at_in(
    read: &IndexRead,
    end: Location,
    kind: u8,
    hash: &Hash,
) -> Result<Option<Location>, StreamError> {
    let key = ObjectKey { kind, hash: *hash };
    Ok(read
        .typed(kind, hash)
        .map_err(|e| store_error(e, Some(key)))?
        .filter(|l| *l < end))
}

/// The record of `key` before `end` (see [`StoreSource`]), every index query in `read`: its
/// original bytes, read and hashed at the place the index gives, or its dropped identity.
fn record_in(
    reader: &StoreReader,
    read: &IndexRead,
    end: Location,
    key: ObjectKey,
) -> Result<Option<StreamRecord>, StreamError> {
    let Some(loc) = at_in(read, end, key.kind, &key.hash)? else {
        return Ok(None);
    };
    count_read(key.kind);
    let err = |e| store_error(e, Some(key));
    if let Some(s) = read.redaction_span_at(&loc).map_err(err)? {
        // the removed frame's encoding, from the raw kind its header keeps
        let raw = match reader.segments().header(loc) {
            Ok(Some((_, raw, _))) => raw,
            Ok(None) => return Err(err(StoreError::corrupt_at(loc))),
            Err(e) => return Err(err(StoreError::Io(e))),
        };
        let unknown =
            || StreamError::bad_record(0, 0, Reason::UnknownEncodingVersion).with_object(Some(key));
        let mut encoding = crate::dump::dropped_encoding(raw).map_err(|_| unknown())?;
        // a marked removed change has the encoding its residue records (a foreign change 2,
        // a port 3 or 4): the header's marker alone does not tell them apart
        if encoding != 0
            && let Some(r) = s.span.residue
        {
            let at = read
                .typed(kinds::REDACTION_RESIDUE, &r)
                .map_err(err)?
                .ok_or(StoreError::NotFound(r))
                .map_err(err)?;
            let (raw, payload) = reader
                .get_kind_raw_in(read, kinds::REDACTION_RESIDUE, &r, at)
                .map_err(err)?;
            let residue: rdy_model::redaction::RedactionResidue =
                crate::codec::decode_record(raw, &payload).map_err(err)?;
            encoding = crate::redaction::source_encoding(&residue)
                .filter(|e| *e != 0)
                .ok_or_else(unknown)?;
        }
        return Ok(Some(StreamRecord::Dropped {
            key,
            encoding,
            original_len: s.span.len,
            apply: s.apply,
            residue: s.span.residue,
        }));
    }
    let (raw, payload) = reader
        .get_kind_raw_in(read, key.kind, &key.hash, loc)
        .map_err(err)?;
    let encoding = crate::codec::split(raw, &payload)
        .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(key)))?
        .version;
    Ok(Some(StreamRecord::Present {
        key,
        encoding,
        payload,
    }))
}

/// The objects that a carried span of a record before the source's end names, while no
/// validated apply of the store before that end covers that span, each with the first carried
/// record (in log order) that names it. A span covers when the active mask holds its frame with
/// an apply as its proof: a held span, or one only a carried record explains, does not.
fn uncovered_carried(source: &WalkSource) -> Result<BTreeMap<ObjectKey, Hash>, StreamError> {
    let (read, end) = (&source.read, source.end);
    let mut out: BTreeMap<ObjectKey, Hash> = BTreeMap::new();
    let mut failed: Option<StreamError> = None;
    let mut visit = |c: crate::redaction_carried::CarriedAt| -> Result<(), StoreError> {
        for s in &c.record.spans {
            let loc = Location {
                segment: s.place.segment,
                offset: s.place.offset,
            };
            let covered = match read.redaction_span_at(&loc)? {
                Some(row) => read
                    .redaction_applied(&row.request)?
                    .is_some_and(|(apply, at)| apply == row.apply && at < end),
                None => false,
            };
            if !covered {
                let key = ObjectKey {
                    kind: s.kind,
                    hash: s.hash,
                };
                if !out.contains_key(&key) {
                    if out.len() >= MAX_SEEN {
                        failed = Some(StreamError::limit(None, 0, LIMIT_OBJECT_RECORDS));
                        return Err(StoreError::Refused("the carried pass stopped".into()));
                    }
                    out.insert(key, c.hash);
                }
            }
        }
        Ok(())
    };
    let walked = source.reader.visit_carried_in(read, end, &mut visit);
    if let Some(e) = failed {
        return Err(e);
    }
    walked.map_err(|e| store_error(e, None))?;
    Ok(out)
}

/// A store failure while a closure reads its source: an I/O failure is E_IO; a missing object
/// E_UNRESOLVED_REF; a stored record that does not decode E_BAD_RECORD `record does not decode`
/// (run rdy fsck at the source); a signing read over its bound E_LIMIT with that bound; any
/// other store refusal E_IO with the store's own text.
pub(crate) fn store_error(e: StoreError, object: Option<ObjectKey>) -> StreamError {
    match e {
        StoreError::Io(io) => StreamError::io(None, 0, &io).with_object(object),
        StoreError::NotFound(hash) => {
            let key = object.unwrap_or(ObjectKey { kind: 0, hash });
            StreamError::unresolved(0, 0, key)
        }
        StoreError::Decode(_) | StoreError::RedactionCorrupt { .. } => {
            StreamError::bad_record(0, 0, Reason::RecordDoesNotDecode).with_object(object)
        }
        StoreError::Refused(m) if m.starts_with("signing input exceeds ") => {
            StreamError::limit(None, 0, &m["signing input exceeds ".len()..]).with_object(object)
        }
        other => {
            StreamError::io(None, 0, &std::io::Error::other(other.to_string())).with_object(object)
        }
    }
}

/// The refusal of a closure that reaches the foreign entry `k`: `object is outside the tag
/// closure`, naming it. A foreign entry belongs to the project's foreign log, never to a tag.
fn outside_closure(k: ObjectKey) -> StreamError {
    StreamError::bad_record(0, 0, Reason::OutsideTagClosure).with_object(Some(k))
}

/// The walk of one closure.
struct Walk<'a> {
    source: WalkSource<'a>,
    /// The source store's features: the links a record names follow them.
    features: crate::format::StoreFeatures,
    /// Whether the features list `snapshot_delta`: each landing attaches its delta.
    deltas: bool,
    /// What the walk exports: a tag, canon or view history.
    purpose: StreamPurpose,
    root: ObjectKey,
    /// The features the emitted records need, no repeats.
    needs: Vec<crate::format::StoreFeature>,
    /// The landings whose tags a canon history's tag pass looked for.
    tags_asked: HashSet<Hash>,
    /// The records found so far, known records included; an emitted record with the keys it
    /// needs, a known record with none (its links are released once reached).
    nodes: BTreeMap<ObjectKey, Node>,
    /// Every key met: a record found or queued, or a known key the source does not hold.
    seen: HashSet<ObjectKey>,
    queue: Vec<ObjectKey>,
    /// The keys the receiver claims to hold.
    known: &'a BTreeSet<ObjectKey>,
    /// The bounds the walk charges.
    bounds: WalkBounds,
    /// The emitted records found: not in `known`.
    records: u64,
    /// The keys met that are not in `known`.
    met: usize,
    /// The edges the emitted records carry, summed ([`WalkBounds`]).
    edges: u64,
    /// The landings and tags whose answers a pass looked for.
    asked: HashSet<Hash>,
    /// The objects that a carried span names and no apply covers, each with the first carried
    /// record that names it.
    carried: BTreeMap<ObjectKey, Hash>,
    /// Whether the walk is fsck's read of landings ([`history_landings_before`]): it leaves out
    /// what an export refuses and keeps no links.
    lenient: bool,
    /// The one walk's state, for a pull with a base.
    one: Option<Box<OneWalk>>,
}

/// The one walk of a pull with a base (D-5Y276 (a) and (d)): its own state beside the walk's.
struct OneWalk {
    /// The base: the held keys are its link closure over the walk's graph, with `known`.
    base: ObjectKey,
    /// The held landings of the canon chain whose payload the walk does not go into: the base
    /// and its `prev` chain, when (d) applies ([`held_spine`]); else none.
    spine: HashSet<Hash>,
    /// The snapshot deltas of the landings of `spine`, each with its landing: held (each held
    /// landing comes with its one delta), and payload the walk does not go into, though a later
    /// delta names one as its base.
    deltas: HashMap<Hash, Hash>,
    /// The held proposal versions that a landing of `spine`, or such a version, names, each
    /// with that landing.
    proposals: HashMap<Hash, Hash>,
    /// The held payload keys the walk met and did not read.
    skipped: BTreeSet<ObjectKey>,
    /// The landings [`held_spine`] read, which the walk's expansion takes instead of reading
    /// them again.
    cache: HashMap<ObjectKey, StreamRecord>,
    /// The held keys, once the walk's forward links first reached their fixed point.
    held: Option<BTreeSet<ObjectKey>>,
    /// The records in the order the walk expanded them: the bounds are charged in that order.
    order: Vec<ObjectKey>,
    /// Whether the pass over the removal requests ran.
    requested: bool,
    /// Whether a pass met what it cannot decide without the payload walk.
    undecided: bool,
    /// Whether the forward links from the root did not reach the base.
    unreached: bool,
    /// The cursor walk's state, for a pull with a trusted cursor.
    cursor: Option<CursorWalk>,
}

/// The cursor walk of a pull with a trusted cursor (D-5Y276 (b), D-FAPGJ): the one walk that
/// stops at held records instead of walking through them. A record is held when the one walk's
/// (d) places it in the held spine's payload: a landing of the spine, a change whose `LANDED`
/// landing is one, a block version such a change produces, a spine landing's delta, proposal
/// version or state map. Every other record it reaches is walked; one the receiver holds still
/// leaves the batch through `known`, and otherwise travels as a key the receiver already has.
struct CursorWalk {
    /// The cursor's end: a record whose first frame lies before it was there at the receiver's
    /// last complete pull.
    after: Location,
    /// The attachment records after the cursor's end that have not joined the walk.
    candidates: Vec<ObjectKey>,
    /// The proposal versions the spine's landings name (`proposal`, `approved_version`).
    proposals: HashSet<Hash>,
    /// The state maps the spine's landings name.
    states: HashSet<Hash>,
    /// Whether the walk reached a record before the cursor's end that an attachment can
    /// target: its attachments before the cursor's end are no part of the scan, so the
    /// attachment passes run as in the one walk.
    passes: bool,
    /// Whether a candidate could not be placed in or out of the closure: the one walk decides.
    unknown: bool,
    /// The records the placement of the candidates read, kept for the next round.
    reads: HashMap<ObjectKey, Option<StreamRecord>>,
}

/// Where a later attachment's target lies: in the closure, out of it, or not known without
/// the one walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placed {
    In,
    Out,
    Unknown,
}

impl Placed {
    /// In when one of `all` is, else Unknown when one is, else Out.
    fn any(all: impl IntoIterator<Item = Placed>) -> Placed {
        let mut out = Placed::Out;
        for p in all {
            match p {
                Placed::In => return Placed::In,
                Placed::Unknown => out = Placed::Unknown,
                Placed::Out => {}
            }
        }
        out
    }
}

impl OneWalk {
    fn new(base: ObjectKey, spine: HeldSpine) -> Box<OneWalk> {
        Box::new(OneWalk {
            base,
            spine: spine.landings,
            deltas: spine.deltas,
            cache: spine.cache,
            proposals: HashMap::new(),
            skipped: BTreeSet::new(),
            held: None,
            order: Vec::new(),
            requested: false,
            undecided: false,
            unreached: false,
            cursor: None,
        })
    }

    /// The cursor walk with `base`, the held `spine` (not empty) and the trusted cursor's
    /// `scan`. The proposal versions and state maps of the spine's landings come from the
    /// landings [`held_spine`] read.
    fn since(
        base: ObjectKey,
        spine: HeldSpine,
        scan: CursorScan,
    ) -> Result<Box<OneWalk>, StreamError> {
        let (mut proposals, mut states) = (HashSet::new(), HashSet::new());
        for h in &spine.landings {
            let key = ObjectKey {
                kind: kinds::LANDING,
                hash: *h,
            };
            let Some(StreamRecord::Present { payload, .. }) = spine.cache.get(&key) else {
                continue;
            };
            let raw = spine.cache[&key].raw_kind();
            let landing = crate::codec::decode_bounded::<LandingRecord>(raw, payload)
                .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(key)))?;
            proposals.insert(landing.proposal);
            proposals.extend(landing.approved_version);
            states.insert(landing.state);
        }
        let mut one = OneWalk::new(base, spine);
        // the removal requests of held changes: from the scan, as every later attachment
        one.requested = true;
        one.cursor = Some(CursorWalk {
            after: scan.after,
            candidates: scan.candidates,
            proposals,
            states,
            passes: false,
            unknown: false,
            reads: HashMap::new(),
        });
        Ok(one)
    }
}

/// What [`held_spine`] finds: the held landings of the canon chain, their snapshot deltas, and
/// the landings it read.
#[derive(Clone, Default)]
struct HeldSpine {
    landings: HashSet<Hash>,
    deltas: HashMap<Hash, Hash>,
    cache: HashMap<ObjectKey, StreamRecord>,
}

/// How a one walk ended.
enum OneOutcome {
    /// The batch, the same as the full walk's.
    Done(Box<Batch>),
    /// The base is not in the walk's graph: the full walk finds its link closure apart.
    Unreached,
    /// What the skipped payload holds cannot be told without its walk.
    Undecided,
}

/// The one walk from `root` with `one`'s base; returns the walk's source for a walk again.
fn one_walk_from<'a>(
    source: WalkSource<'a>,
    purpose: StreamPurpose,
    root: ObjectKey,
    known: &'a BTreeSet<ObjectKey>,
    one: Box<OneWalk>,
) -> Result<(WalkSource<'a>, OneOutcome), StreamError> {
    let w = walk_from(
        source,
        purpose,
        &[root],
        known,
        WalkBounds::UPLOAD,
        false,
        Some(one),
    )?;
    w.finish_one()
}

/// The held landings of the canon chain whose payload a canon pull with `base` need not walk
/// (D-5Y276 (d), O2): `base` and its `prev` chain, when the root is on canon's chain as the
/// walk's read transaction holds it (a change it carries has it as its `LANDED` landing) and
/// `base` is on the root's `prev` chain. Then a change of that payload is exactly one whose
/// `LANDED` landing is one of them, and a block version one that such a change produces.
///
/// None (and the walk goes into all payload) for a view history; when the store may mask a
/// frame, holds a carried span no apply covers, a removal apply, an alternative set, or only
/// part of its history; or when the root carries no change. Returns the landings read on the
/// root's `prev` chain too, which the walk takes instead of reading them again.
fn held_spine(
    source: &mut WalkSource,
    purpose: StreamPurpose,
    root: ObjectKey,
    base: ObjectKey,
) -> Result<HeldSpine, StreamError> {
    let none = || Ok(HeldSpine::default());
    if purpose != StreamPurpose::CanonHistory || source.read.may_mask() {
        return none();
    }
    let features = source
        .reader
        .store_features_in(&source.read)
        .map_err(|e| store_error(e, Some(root)))?;
    if features.has(crate::format::FEATURE_PARTIAL_HISTORY) {
        return none();
    }
    for kind in [kinds::REDACTION_APPLY, kinds::ALT_SET] {
        if holds_any(&source.read, kind)? {
            return none();
        }
    }
    if !uncovered_carried(source)?.is_empty() {
        return none();
    }
    let mut cache: HashMap<ObjectKey, StreamRecord> = HashMap::new();
    let mut spine: HashSet<Hash> = HashSet::new();
    let mut at = Some(root.hash);
    let mut on_canon = false;
    let mut below = false;
    let mut steps = 0u64;
    while let Some(h) = at {
        let key = ObjectKey {
            kind: kinds::LANDING,
            hash: h,
        };
        steps += 1;
        if steps > MAX_RECORDS || cache.contains_key(&key) {
            return Ok(HeldSpine {
                cache,
                ..HeldSpine::default()
            });
        }
        let Some(record @ StreamRecord::Present { .. }) = source.record(key)? else {
            return Ok(HeldSpine {
                cache,
                ..HeldSpine::default()
            });
        };
        let StreamRecord::Present { payload, .. } = &record else {
            return Ok(HeldSpine {
                cache,
                ..HeldSpine::default()
            });
        };
        let Ok(landing) = crate::codec::decode_bounded::<LandingRecord>(record.raw_kind(), payload)
        else {
            return Ok(HeldSpine {
                cache,
                ..HeldSpine::default()
            });
        };
        if key == root {
            for c in &landing.changes {
                let at = source
                    .read
                    .landing_of(c)
                    .map_err(|e| store_error(e, Some(key)))?;
                if at == Some(root.hash) {
                    on_canon = true;
                    break;
                }
            }
            if !on_canon {
                return Ok(HeldSpine {
                    cache,
                    ..HeldSpine::default()
                });
            }
        }
        below |= key == base;
        if below {
            spine.insert(h);
        }
        cache.insert(key, record);
        at = landing.prev;
    }
    if !below {
        spine.clear();
    }
    let mut deltas = HashMap::new();
    for h in &spine {
        if let Some(d) = source.snapshot_delta_of(h)? {
            deltas.insert(d, *h);
        }
    }
    Ok(HeldSpine {
        landings: spine,
        deltas,
        cache,
    })
}

/// Whether `read` holds any object of `kind`, wherever its frame lies.
fn holds_any(read: &IndexRead, kind: u8) -> Result<bool, StreamError> {
    let mut any = false;
    let walked = read.for_each_object_of(kind, |_| {
        any = true;
        Err(StoreError::Refused("one is enough".into()))
    });
    if !any {
        walked.map_err(|e| store_error(e, None))?;
    }
    Ok(any)
}

/// One record of the closure.
struct Node {
    /// The keys it needs before it, in `ObjectKey` order, no repeats.
    children: Vec<ObjectKey>,
    /// The removal proof a placeholder names: its apply, a reference that keeps no order.
    proof: Option<ObjectKey>,
    /// Its frame's payload bytes in a batch.
    len: u64,
    /// Whether its attachments were taken.
    attached: bool,
    /// The one walk's facts: whether it is a dropped identity (its links are its removal
    /// proof's, which no held record vouches for), and the features its payload needs.
    dropped: bool,
    needs: Vec<crate::format::StoreFeature>,
}

/// The most objects a carried pass names: an upload's records and its prerequisites.
const MAX_SEEN: usize = MAX_RECORDS as usize + MAX_PREREQUISITES;

impl<'a> Walk<'a> {
    /// Notes `k`: a key met for the first time is queued. The bound (the record bound and the
    /// header's prerequisites) is checked before the sets grow; a known key is not charged to
    /// it, so the keys met stay within that bound and the size of `known`.
    fn reach(&mut self, k: ObjectKey) -> Result<(), StreamError> {
        if self.seen.contains(&k) {
            return Ok(());
        }
        let charged = !self.known.contains(&k);
        // the one walk meets the held keys of the base's link closure too, which that closure
        // bounds apart (`link_closure`)
        let held = if self.one.is_some() {
            MAX_RECORDS as usize
        } else {
            0
        };
        let bound = usize::try_from(self.bounds.records)
            .unwrap_or(usize::MAX)
            .saturating_add(MAX_PREREQUISITES)
            .saturating_add(held);
        if charged && self.met >= bound {
            return Err(StreamError::limit(None, 0, LIMIT_OBJECT_RECORDS));
        }
        let grow = |_| StreamError::allocation(None, 0);
        self.seen.try_reserve(1).map_err(grow)?;
        self.queue.try_reserve(1).map_err(grow)?;
        self.seen.insert(k);
        self.queue.push(k);
        self.met += usize::from(charged);
        Ok(())
    }

    /// Reads record `k` and notes the keys it needs and the proof it names. A known key the
    /// source does not hold is left as it is. An emitted record (one not in `known`) and the
    /// edges it carries are charged to the bounds ([`WalkBounds`]); a known record is not.
    fn expand(&mut self, k: ObjectKey) -> Result<(), StreamError> {
        let charged = !self.known.contains(&k);
        if self.one.is_none() && charged && self.records >= self.bounds.records {
            return Err(StreamError::limit(None, 0, LIMIT_OBJECT_RECORDS));
        }
        if let Some(carried) = self.carried.get(&k) {
            return Err(self.carried_refusal(*carried).with_object(Some(k)));
        }
        if self.lenient {
            return self.expand_lenient(k);
        }
        // a foreign entry is never a tag's history (D-FK58A)
        if k.kind == kinds::FOREIGN {
            return Err(outside_closure(k));
        }
        let cached = self.one.as_mut().and_then(|o| o.cache.remove(&k));
        let record = match cached {
            Some(r) => Some(r),
            None => self.source.record(k)?,
        };
        let Some(record) = record else {
            if !charged {
                return Ok(());
            }
            return Err(StreamError::unresolved(0, 0, k));
        };
        let refs = record
            .refs(&self.features)
            .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(k)))?;
        let mut children = Vec::new();
        children
            .try_reserve_exact(refs.len())
            .map_err(|_| StreamError::allocation(None, 0))?;
        for r in refs {
            children.push(self.resolve(k, r)?);
        }
        children.sort_unstable();
        children.dedup();
        let proof = record.proof();
        if self.one.is_some() {
            return self.expand_one(k, record, children, proof);
        }
        if charged {
            self.edges += children.len() as u64 + u64::from(proof.is_some());
            if self.edges > self.bounds.edges {
                return Err(StreamError::limit(None, 0, LIMIT_GRAPH_EDGES).with_object(Some(k)));
            }
            self.records += 1;
            if let StreamRecord::Present { payload, .. } = &record {
                for f in crate::format::required_features(record.raw_kind(), payload) {
                    if !self.needs.iter().any(|g| g.name == f.name) {
                        self.needs.push(f);
                    }
                }
            }
        }
        for c in children.iter().chain(&proof) {
            self.reach(*c)?;
        }
        // a known record keeps only its key and its attachment flag: its links are reached, and
        // no later step reads them (the batch, its prerequisites and its bytes are the emitted
        // records'; an attachment pass reads keys only)
        let (children, proof, len) = if charged {
            (children, proof, record.frame_len())
        } else {
            (Vec::new(), None, 0)
        };
        self.nodes.insert(
            k,
            Node {
                children,
                proof,
                len,
                attached: false,
                dropped: false,
                needs: Vec::new(),
            },
        );
        Ok(())
    }

    /// The one walk's [`Walk::expand`] of record `k`, read with its links `children` and its
    /// `proof`: it keeps them, whoever holds `k`, and charges nothing yet ([`Walk::finish_one`]
    /// charges the records that are not held). Below a held landing of the canon chain the
    /// walk does not go into payload: the landing's changes, policy block and state map, and
    /// the changes of each proposal version that landing names, are held, and stay unread.
    fn expand_one(
        &mut self,
        k: ObjectKey,
        record: StreamRecord,
        children: Vec<ObjectKey>,
        proof: Option<ObjectKey>,
    ) -> Result<(), StreamError> {
        if self.one.as_ref().is_some_and(|o| o.cursor.is_some()) {
            return self.expand_cursor(k, record, children, proof);
        }
        let o = self.one.as_ref().expect("a one walk");
        let mut owner = if k.kind == kinds::LANDING && o.spine.contains(&k.hash) {
            Some(k.hash)
        } else if k.kind == kinds::PROPOSAL {
            o.proposals.get(&k.hash).copied()
        } else {
            None
        };
        // a held version (a superseded one too) can hold a change that did not land on the
        // spine, whose closure no index places: that landing's payload is walked in full
        if k.kind == kinds::PROPOSAL
            && let Some(l) = owner
        {
            for c in children.iter().filter(|c| c.kind == kinds::CHANGE) {
                if !self.skipped_change(&c.hash)? {
                    self.walk_payload_of(l)?;
                    owner = None;
                    break;
                }
            }
        }
        let skip: &[u8] = match owner {
            Some(_) if k.kind == kinds::LANDING => &[kinds::CHANGE, kinds::BLOCK, kinds::SNAPSHOT],
            Some(_) => &[kinds::CHANGE],
            None => &[],
        };
        for c in children.iter().chain(&proof) {
            let held_delta = c.kind == kinds::SNAPSHOT_DELTA
                && self
                    .one
                    .as_ref()
                    .is_some_and(|o| o.deltas.contains_key(&c.hash));
            if (held_delta || skip.contains(&c.kind))
                && !self.seen.contains(c)
                && self.source.holds(c.kind, &c.hash)?
            {
                let grow = |_| StreamError::allocation(None, 0);
                self.seen.try_reserve(1).map_err(grow)?;
                self.seen.insert(*c);
                self.one.as_mut().expect("a one walk").skipped.insert(*c);
                continue;
            }
            // a proposal version a held landing or version names is held: its changes too
            if let Some(l) = owner
                && c.kind == kinds::PROPOSAL
            {
                self.one
                    .as_mut()
                    .expect("a one walk")
                    .proposals
                    .insert(c.hash, l);
            }
            self.reach(*c)?;
        }
        let needs = match &record {
            StreamRecord::Present { payload, .. } => {
                crate::format::required_features(record.raw_kind(), payload)
            }
            StreamRecord::Dropped { .. } => Vec::new(),
        };
        self.nodes.insert(
            k,
            Node {
                children,
                proof,
                len: record.frame_len(),
                attached: false,
                dropped: matches!(record, StreamRecord::Dropped { .. }),
                needs,
            },
        );
        self.one.as_mut().expect("a one walk").order.push(k);
        Ok(())
    }

    /// The one walk goes into the payload of held landing `l` after all, as into an off-chain
    /// landing's: `l` leaves the spine with its delta and the versions it names, and each key
    /// skipped below them is reached. What the walk decided while `l` was on the spine still
    /// holds: a change the index placed on `l` is in `l`'s closure, which the walk now reads.
    fn walk_payload_of(&mut self, l: Hash) -> Result<(), StreamError> {
        let o = self.one.as_mut().expect("a one walk");
        if !o.spine.remove(&l) {
            return Ok(());
        }
        let mut parents = vec![ObjectKey {
            kind: kinds::LANDING,
            hash: l,
        }];
        o.proposals.retain(|p, at| {
            let mine = *at == l;
            if mine {
                parents.push(ObjectKey {
                    kind: kinds::PROPOSAL,
                    hash: *p,
                });
            }
            !mine
        });
        let mut keys: Vec<ObjectKey> = Vec::new();
        o.deltas.retain(|d, at| {
            let mine = *at == l;
            if mine {
                keys.push(ObjectKey {
                    kind: kinds::SNAPSHOT_DELTA,
                    hash: *d,
                });
            }
            !mine
        });
        // the held keys follow from the graph again, at the next fixed point
        o.held = None;
        for p in &parents {
            if let Some(n) = self.nodes.get(p) {
                keys.extend(n.children.iter().chain(&n.proof).copied());
            }
        }
        for c in keys {
            let o = self.one.as_mut().expect("a one walk");
            if o.skipped.remove(&c) {
                self.seen.remove(&c);
                self.reach(c)?;
            }
        }
        Ok(())
    }

    /// Whether the change `h` is in the closure though the walk did not read it: a held change
    /// the walk skipped, or one whose landing (`LANDED`, with its replays) is a held landing of
    /// the canon chain, whose payload the walk did not go into (O2).
    fn skipped_change(&self, h: &Hash) -> Result<bool, StreamError> {
        let Some(o) = self.one.as_ref() else {
            return Ok(false);
        };
        if o.spine.is_empty() {
            return Ok(false);
        }
        let key = ObjectKey {
            kind: kinds::CHANGE,
            hash: *h,
        };
        if o.skipped.contains(&key) {
            return Ok(true);
        }
        let landing = self
            .source
            .read
            .landing_of(h)
            .map_err(|e| store_error(e, Some(key)))?;
        Ok(landing.is_some_and(|l| o.spine.contains(&l)))
    }

    /// Whether the block version `h` is in the closure though the walk did not read it: a held
    /// version the walk skipped, or one that a skipped change produces (O2: one of its
    /// `producers` passes [`Walk::skipped_change`]).
    fn skipped_block(&self, h: &Hash) -> Result<bool, StreamError> {
        let Some(o) = self.one.as_ref() else {
            return Ok(false);
        };
        if o.spine.is_empty() {
            return Ok(false);
        }
        let key = ObjectKey {
            kind: kinds::BLOCK,
            hash: *h,
        };
        if o.skipped.contains(&key) {
            return Ok(true);
        }
        let producers = self
            .source
            .read
            .producers(h)
            .map_err(|e| store_error(e, Some(key)))?;
        for p in producers {
            if self.skipped_change(&p)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The one walk's held keys: `known`, and the link closure of the base over the walk's own
    /// graph, with `link_closure`'s rules (forward links only; a dropped record's links are no
    /// part of it; each held landing with its one snapshot delta). Below a held landing the
    /// skipped payload is held, and so is each change and block version of the graph that it
    /// holds ([`Walk::skipped_change`], [`Walk::skipped_block`]). At most [`MAX_RECORDS`] keys
    /// of the base's closure, as `link_closure`.
    fn held_closure(&mut self) -> Result<BTreeSet<ObjectKey>, StreamError> {
        let o = self.one.as_ref().expect("a one walk");
        let mut queue: Vec<ObjectKey> = vec![o.base];
        queue.extend(o.skipped.iter().copied());
        if !o.spine.is_empty() {
            for k in self.nodes.keys() {
                let payload = match k.kind {
                    kinds::CHANGE => self.skipped_change(&k.hash)?,
                    kinds::BLOCK => self.skipped_block(&k.hash)?,
                    _ => false,
                };
                if payload {
                    queue.push(*k);
                }
            }
        }
        let o = self.one.as_ref().expect("a one walk");
        let mut seen: HashSet<ObjectKey> = queue.iter().copied().collect();
        let mut held: BTreeSet<ObjectKey> = BTreeSet::new();
        while let Some(k) = queue.pop() {
            let node = self.nodes.get(&k);
            if node.is_none() && !o.skipped.contains(&k) {
                continue;
            }
            held.insert(k);
            if held.len() as u64 > MAX_RECORDS {
                return Err(StreamError::limit(None, 0, LIMIT_OBJECT_RECORDS));
            }
            let Some(n) = node else {
                continue;
            };
            if k.kind == kinds::LANDING
                && let Some(d) = self.source.snapshot_delta_of(&k.hash)?
            {
                held.insert(ObjectKey {
                    kind: kinds::SNAPSHOT_DELTA,
                    hash: d,
                });
            }
            if n.dropped {
                continue;
            }
            for c in n.children.iter() {
                if seen.insert(*c) {
                    queue.push(*c);
                }
            }
        }
        held.extend(self.known.iter().copied());
        Ok(held)
    }

    /// The one walk's end: the batch of the records it found that are not held, charged to the
    /// bounds in the order the walk expanded them, as the full walk charges them. Undecided
    /// when a record that is not held could still be in the skipped payload (an intent, a blob
    /// manifest or a chunk the walk reached from outside it), or when a pass met what it cannot
    /// decide.
    fn finish_one(mut self) -> Result<(WalkSource<'a>, OneOutcome), StreamError> {
        if self.one.as_ref().is_some_and(|o| o.cursor.is_some()) {
            return self.finish_cursor();
        }
        let o = self.one.take().expect("a one walk");
        if o.unreached {
            return Ok((self.source, OneOutcome::Unreached));
        }
        self.one = Some(o);
        let held = crate::phase::time("walk.held", || self.held_closure())?;
        let o = self.one.take().expect("a one walk");
        let undecided = o.undecided
            || (!o.spine.is_empty()
                && self.nodes.keys().any(|k| {
                    !held.contains(k)
                        && matches!(
                            k.kind,
                            kinds::INTENT
                                | kinds::ALT_SET
                                | kinds::BLOB_MANIFEST
                                | kinds::BLOB_CHUNK
                        )
                }));
        if undecided {
            return Ok((self.source, OneOutcome::Undecided));
        }
        let (mut records, mut edges) = (0u64, 0u64);
        let mut needs: Vec<crate::format::StoreFeature> = Vec::new();
        for k in &o.order {
            if held.contains(k) {
                continue;
            }
            if records >= self.bounds.records {
                return Err(StreamError::limit(None, 0, LIMIT_OBJECT_RECORDS));
            }
            let n = &self.nodes[k];
            edges += n.children.len() as u64 + u64::from(n.proof.is_some());
            if edges > self.bounds.edges {
                return Err(StreamError::limit(None, 0, LIMIT_GRAPH_EDGES).with_object(Some(*k)));
            }
            records += 1;
            for f in &n.needs {
                if !needs.iter().any(|g| g.name == f.name) {
                    needs.push(f.clone());
                }
            }
        }
        let needs = crate::format::StoreFeatures::of(needs);
        let b = assemble(
            self.purpose,
            self.root,
            &self.features,
            needs,
            std::mem::take(&mut self.nodes),
            &held,
        )?;
        Ok((self.source, OneOutcome::Done(Box::new(b))))
    }

    /// Whether the cursor walk stops at `k`: a key the source holds that the held spine's
    /// payload holds ([`CursorWalk`]). False outside a cursor walk.
    fn cursor_held(&self, k: ObjectKey) -> Result<bool, StreamError> {
        let Some(o) = self.one.as_ref() else {
            return Ok(false);
        };
        let Some(c) = o.cursor.as_ref() else {
            return Ok(false);
        };
        let held = match k.kind {
            kinds::LANDING => o.spine.contains(&k.hash),
            kinds::CHANGE => self.skipped_change(&k.hash)?,
            kinds::BLOCK => self.skipped_block(&k.hash)?,
            kinds::SNAPSHOT_DELTA => o.deltas.contains_key(&k.hash),
            kinds::PROPOSAL => c.proposals.contains(&k.hash),
            kinds::SNAPSHOT => c.states.contains(&k.hash),
            _ => false,
        };
        Ok(held && self.source.holds(k.kind, &k.hash)?)
    }

    /// Notes held key `k` as met and not read: the walk does not go into it.
    fn skip(&mut self, k: ObjectKey) -> Result<(), StreamError> {
        let grow = |_| StreamError::allocation(None, 0);
        self.seen.try_reserve(1).map_err(grow)?;
        self.seen.insert(k);
        self.one.as_mut().expect("a one walk").skipped.insert(k);
        Ok(())
    }

    /// The cursor walk's [`Walk::expand_one`]: record `k` keeps its links, and each link to a
    /// held key ([`Walk::cursor_held`]) is not followed. A record before the cursor's end that
    /// an attachment pass can attach to turns the passes on.
    fn expand_cursor(
        &mut self,
        k: ObjectKey,
        record: StreamRecord,
        children: Vec<ObjectKey>,
        proof: Option<ObjectKey>,
    ) -> Result<(), StreamError> {
        for c in children.iter().chain(&proof) {
            if !self.seen.contains(c) && self.cursor_held(*c)? {
                self.skip(*c)?;
                continue;
            }
            self.reach(*c)?;
        }
        let passes = self
            .one
            .as_ref()
            .and_then(|o| o.cursor.as_ref())
            .is_some_and(|c| c.passes);
        if !passes
            && matches!(
                k.kind,
                kinds::LANDING
                    | kinds::TAG
                    | kinds::DISPUTE
                    | kinds::CHANGE
                    | kinds::PROPOSAL
                    | kinds::CHECK_REQUEST
            )
        {
            let at = self.source.at(k.kind, &k.hash)?;
            let c = self
                .one
                .as_mut()
                .and_then(|o| o.cursor.as_mut())
                .expect("a cursor walk");
            c.passes = at.is_some_and(|at| at < c.after);
        }
        let needs = match &record {
            StreamRecord::Present { payload, .. } => {
                crate::format::required_features(record.raw_kind(), payload)
            }
            StreamRecord::Dropped { .. } => Vec::new(),
        };
        self.nodes.insert(
            k,
            Node {
                children,
                proof,
                len: record.frame_len(),
                attached: false,
                dropped: matches!(record, StreamRecord::Dropped { .. }),
                needs,
            },
        );
        self.one.as_mut().expect("a one walk").order.push(k);
        Ok(())
    }

    /// The cursor walk's pass over the scan's candidates: each later attachment whose target is
    /// in the closure joins the walk (its own links follow). One whose target cannot be placed
    /// without the one walk marks the walk unknown; the next round places it again, since the
    /// walk may have reached its target meanwhile. Returns whether one joined.
    fn attach_scanned(&mut self) -> Result<bool, StreamError> {
        let Some(c) = self.one.as_mut().and_then(|o| o.cursor.as_mut()) else {
            return Ok(false);
        };
        let candidates = std::mem::take(&mut c.candidates);
        let mut pending = Vec::new();
        let mut joined = Vec::new();
        let mut unknown = false;
        for k in candidates {
            if self.seen.contains(&k) {
                continue;
            }
            match self.placed_attachment(k)? {
                Placed::In => joined.push(k),
                Placed::Out => pending.push(k),
                Placed::Unknown => {
                    unknown = true;
                    pending.push(k);
                }
            }
        }
        let c = self
            .one
            .as_mut()
            .and_then(|o| o.cursor.as_mut())
            .expect("a cursor walk");
        c.candidates = pending;
        c.unknown = unknown;
        let any = !joined.is_empty();
        for k in joined {
            self.reach(k)?;
        }
        Ok(any)
    }

    /// The record of `k` before the end, read once for the cursor walk's placements.
    fn placement_read(&mut self, k: ObjectKey) -> Result<Option<StreamRecord>, StreamError> {
        let c = self
            .one
            .as_ref()
            .and_then(|o| o.cursor.as_ref())
            .expect("a cursor walk");
        if let Some(r) = c.reads.get(&k) {
            return Ok(r.clone());
        }
        let r = record_in(self.source.reader, &self.source.read, self.source.end, k)?;
        self.one
            .as_mut()
            .and_then(|o| o.cursor.as_mut())
            .expect("a cursor walk")
            .reads
            .insert(k, r.clone());
        Ok(r)
    }

    /// The record of `k` decoded as a `T`; None when it is not stored before the end, is a
    /// dropped identity, or does not decode (the one walk then decides, and refuses as it
    /// refuses).
    fn placement_decode<T: serde::de::DeserializeOwned + 'static>(
        &mut self,
        k: ObjectKey,
    ) -> Result<Option<T>, StreamError> {
        let Some(r @ StreamRecord::Present { .. }) = self.placement_read(k)? else {
            return Ok(None);
        };
        let StreamRecord::Present { payload, .. } = &r else {
            return Ok(None);
        };
        Ok(crate::codec::decode_bounded::<T>(r.raw_kind(), payload).ok())
    }

    /// Whether the store holds `k` before the end and the walk did not reach it: Unknown
    /// (another record the one walk reaches may name it), else Out.
    fn unplaced(&self, k: ObjectKey) -> Result<Placed, StreamError> {
        Ok(if self.source.holds(k.kind, &k.hash)? {
            Placed::Unknown
        } else {
            Placed::Out
        })
    }

    /// Where landing `h` lies: in the closure when the walk reached it or it is a held landing
    /// of the spine.
    fn placed_landing(&self, h: Hash) -> Result<Placed, StreamError> {
        let k = ObjectKey {
            kind: kinds::LANDING,
            hash: h,
        };
        let spine = self.one.as_ref().is_some_and(|o| o.spine.contains(&h));
        if spine || self.nodes.contains_key(&k) {
            return Ok(Placed::In);
        }
        self.unplaced(k)
    }

    /// Where tag `h` lies: a canon history's tag is in the closure when its landing is.
    fn placed_tag(&mut self, h: Hash) -> Result<Placed, StreamError> {
        let k = ObjectKey {
            kind: kinds::TAG,
            hash: h,
        };
        if self.nodes.contains_key(&k) {
            return Ok(Placed::In);
        }
        if !self.source.holds(k.kind, &k.hash)? {
            return Ok(Placed::Out);
        }
        match self.placement_decode::<Tag>(k)? {
            Some(t) => self.placed_landing(t.landing),
            None => Ok(Placed::Unknown),
        }
    }

    /// Where the target `h` of an answer or a signature lies: a landing or a tag.
    fn placed_target(&mut self, h: Hash) -> Result<Placed, StreamError> {
        let landing = self.placed_landing(h)?;
        if landing == Placed::In {
            return Ok(Placed::In);
        }
        let tag = self.placed_tag(h)?;
        Ok(Placed::any([landing, tag]))
    }

    /// Where change `h` lies: in the closure when the walk reached it or the held spine's
    /// payload holds it.
    fn placed_change(&self, h: Hash) -> Result<Placed, StreamError> {
        let k = ObjectKey {
            kind: kinds::CHANGE,
            hash: h,
        };
        if self.nodes.contains_key(&k) || self.skipped_change(&h)? {
            return Ok(Placed::In);
        }
        self.unplaced(k)
    }

    /// Where proposal version `h` lies: in the closure when the walk reached it or a held
    /// landing of the spine names it.
    fn placed_version(&self, h: Hash) -> Result<Placed, StreamError> {
        let k = ObjectKey {
            kind: kinds::PROPOSAL,
            hash: h,
        };
        let named = self
            .one
            .as_ref()
            .and_then(|o| o.cursor.as_ref())
            .is_some_and(|c| c.proposals.contains(&h));
        if named || self.nodes.contains_key(&k) {
            return Ok(Placed::In);
        }
        self.unplaced(k)
    }

    /// Where check request `h` lies: in the closure when the walk reached it, or when its
    /// subject's change or version is.
    fn placed_check(&mut self, h: Hash) -> Result<Placed, StreamError> {
        let k = ObjectKey {
            kind: kinds::CHECK_REQUEST,
            hash: h,
        };
        if self.nodes.contains_key(&k) {
            return Ok(Placed::In);
        }
        if !self.source.holds(k.kind, &k.hash)? {
            return Ok(Placed::Out);
        }
        match self.placement_decode::<rdy_model::check_request::CheckRequest>(k)? {
            Some(c) => self.placed_subject(&c),
            None => Ok(Placed::Unknown),
        }
    }

    /// Where the subject of check request `c` lies: its change or its version.
    fn placed_subject(
        &self,
        c: &rdy_model::check_request::CheckRequest,
    ) -> Result<Placed, StreamError> {
        let change = match c.subject.change {
            Some(h) => self.placed_change(h)?,
            None => Placed::Out,
        };
        let version = match c.subject.version {
            Some(h) => self.placed_version(h)?,
            None => Placed::Out,
        };
        Ok(Placed::any([change, version]))
    }

    /// Where the scan's attachment `k` lies: in the closure when its target is, as the one
    /// walk's attachments and passes take it (an answer of a closure landing or tag, a
    /// signature the index gives a closure landing or tag, the sealed plan the index gives a
    /// closure landing, a tag, dispute, resolution, check request, review or removal request
    /// of a closure record).
    fn placed_attachment(&mut self, k: ObjectKey) -> Result<Placed, StreamError> {
        let end = self.source.end;
        let err = |e| store_error(e, Some(k));
        let unknown = Ok(Placed::Unknown);
        match k.kind {
            kinds::ANSWER => {
                let Some(a) = self.placement_decode::<Answer>(k)? else {
                    return unknown;
                };
                let mut all = Vec::with_capacity(a.targets.len());
                for t in a.targets {
                    all.push(self.placed_target(t)?);
                }
                Ok(Placed::any(all))
            }
            kinds::SIGNATURE => {
                let Some(s) = self.placement_decode::<rdy_model::signature::Signature>(k)? else {
                    return unknown;
                };
                let placed = self.placed_target(s.subject)?;
                if placed != Placed::In {
                    return Ok(placed);
                }
                // the signatures the index gives the subject, within its bound
                let given = self
                    .source
                    .read
                    .signatures_before(&s.subject, crate::signature::MAX_PER_SUBJECT, end)
                    .map_err(err)?;
                Ok(if given.contains(&k.hash) {
                    Placed::In
                } else {
                    Placed::Out
                })
            }
            kinds::PLAN => {
                let Some(p) = self.placement_decode::<rdy_model::plan::Plan>(k)? else {
                    return unknown;
                };
                let Some(seal) = p.seal else {
                    return Ok(Placed::Out);
                };
                let placed = self.placed_landing(seal.landing)?;
                if placed != Placed::In {
                    return Ok(placed);
                }
                let sealed = self
                    .source
                    .read
                    .plan_seal(&seal.landing)
                    .map_err(err)?
                    .filter(|(_, at)| *at < end);
                Ok(if sealed.is_some_and(|(h, _)| h == k.hash) {
                    Placed::In
                } else {
                    Placed::Out
                })
            }
            kinds::TAG => {
                let Some(t) = self.placement_decode::<Tag>(k)? else {
                    return unknown;
                };
                self.placed_landing(t.landing)
            }
            kinds::DISPUTE => {
                let Some(d) = self.placement_decode::<rdy_model::dispute::Dispute>(k)? else {
                    return unknown;
                };
                self.placed_landing(d.landing)
            }
            kinds::DISPUTE_RESOLUTION => {
                let Some(r) = self.placement_decode::<rdy_model::dispute::DisputeResolution>(k)?
                else {
                    return unknown;
                };
                let dispute = ObjectKey {
                    kind: kinds::DISPUTE,
                    hash: r.dispute,
                };
                if self.nodes.contains_key(&dispute) {
                    return Ok(Placed::In);
                }
                if !self.source.holds(dispute.kind, &dispute.hash)? {
                    return Ok(Placed::Out);
                }
                match self.placement_decode::<rdy_model::dispute::Dispute>(dispute)? {
                    Some(d) => self.placed_landing(d.landing),
                    None => unknown,
                }
            }
            kinds::CHECK_REQUEST => {
                let Some(c) = self.placement_decode::<rdy_model::check_request::CheckRequest>(k)?
                else {
                    return unknown;
                };
                self.placed_subject(&c)
            }
            kinds::REVIEW => {
                let Some(v) = self.placement_decode::<rdy_model::Review>(k)? else {
                    return unknown;
                };
                match v.subject {
                    rdy_model::ReviewSubject::Check { request } => self.placed_check(request),
                    _ => Ok(Placed::Out),
                }
            }
            kinds::REDACTION => {
                let Some(r) = self.placement_decode::<rdy_model::redaction::Redaction>(k)? else {
                    return unknown;
                };
                let placed = self.placed_change(r.carrier)?;
                if placed != Placed::In {
                    return Ok(placed);
                }
                // the first request the index keeps for the carrier, as the one walk takes it
                let first = self
                    .source
                    .read
                    .redaction_carrier(&r.carrier)
                    .map_err(err)?;
                Ok(if first == Some(k.hash) {
                    Placed::In
                } else {
                    Placed::Out
                })
            }
            _ => Ok(Placed::Out),
        }
    }

    /// The cursor walk's end: the batch of the records it reached that `known` does not hold,
    /// charged to the bounds in the order the walk expanded them. Undecided when a later
    /// attachment could not be placed, or a pass met what it cannot decide.
    fn finish_cursor(mut self) -> Result<(WalkSource<'a>, OneOutcome), StreamError> {
        let o = self.one.take().expect("a one walk");
        let c = o.cursor.as_ref().expect("a cursor walk");
        if o.undecided || c.unknown {
            return Ok((self.source, OneOutcome::Undecided));
        }
        let (mut records, mut edges) = (0u64, 0u64);
        let mut needs: Vec<crate::format::StoreFeature> = Vec::new();
        for k in &o.order {
            if self.known.contains(k) {
                continue;
            }
            if records >= self.bounds.records {
                return Err(StreamError::limit(None, 0, LIMIT_OBJECT_RECORDS));
            }
            let n = &self.nodes[k];
            edges += n.children.len() as u64 + u64::from(n.proof.is_some());
            if edges > self.bounds.edges {
                return Err(StreamError::limit(None, 0, LIMIT_GRAPH_EDGES).with_object(Some(*k)));
            }
            records += 1;
            for f in &n.needs {
                if !needs.iter().any(|g| g.name == f.name) {
                    needs.push(f.clone());
                }
            }
        }
        let needs = crate::format::StoreFeatures::of(needs);
        let b = assemble(
            self.purpose,
            self.root,
            &self.features,
            needs,
            std::mem::take(&mut self.nodes),
            self.known,
        )?;
        Ok((self.source, OneOutcome::Done(Box::new(b))))
    }

    /// The one walk's pass over the removal requests, once, when it skips held payload: each
    /// REDACTION whose carrier is a change in the skipped payload, as [`Walk::attachments`]
    /// takes the request of a change it read (the first request the index keeps for that
    /// carrier). Returns whether one joined. A request that does not decode leaves the walk
    /// undecided.
    fn attach_requests(&mut self) -> Result<bool, StreamError> {
        let Some(o) = self.one.as_ref() else {
            return Ok(false);
        };
        if o.spine.is_empty() || o.requested {
            return Ok(false);
        }
        self.one.as_mut().expect("a one walk").requested = true;
        let mut hashes: Vec<Hash> = Vec::new();
        self.source.reader.note_kind_walk();
        self.source
            .read
            .for_each_object_of(kinds::REDACTION, |h| {
                hashes.push(h);
                Ok(())
            })
            .map_err(|e| store_error(e, None))?;
        let mut found = Vec::new();
        for h in hashes {
            let key = ObjectKey {
                kind: kinds::REDACTION,
                hash: h,
            };
            if self.seen.contains(&key) {
                continue;
            }
            let Some(r @ StreamRecord::Present { .. }) =
                record_in(self.source.reader, &self.source.read, self.source.end, key)?
            else {
                continue;
            };
            let StreamRecord::Present { payload, .. } = &r else {
                continue;
            };
            let Ok(request) = crate::codec::decode_bounded::<rdy_model::redaction::Redaction>(
                r.raw_kind(),
                payload,
            ) else {
                self.one.as_mut().expect("a one walk").undecided = true;
                continue;
            };
            let carrier = ObjectKey {
                kind: kinds::CHANGE,
                hash: request.carrier,
            };
            // a carrier the walk read takes its request through its own attachments
            if self.nodes.contains_key(&carrier) || !self.skipped_change(&carrier.hash)? {
                continue;
            }
            let first = self
                .source
                .read
                .redaction_carrier(&carrier.hash)
                .map_err(|e| store_error(e, Some(carrier)))?;
            if first == Some(h) {
                found.push(key);
            }
        }
        let joined = !found.is_empty();
        for k in found {
            self.reach(k)?;
        }
        Ok(joined)
    }

    /// A lenient walk's [`Walk::expand`]: record `k` reaches the keys it links, and keeps none.
    /// A foreign entry, a key the store does not hold and a record whose links do not decode
    /// reach nothing; a kind-None link that names no held portable object, or more than one, is
    /// left out.
    fn expand_lenient(&mut self, k: ObjectKey) -> Result<(), StreamError> {
        if k.kind == kinds::FOREIGN {
            return Ok(());
        }
        let Some(record) = self.source.record(k)? else {
            return Ok(());
        };
        let Ok(refs) = record.refs(&self.features) else {
            return Ok(());
        };
        for r in refs {
            let target = match r.kind {
                Some(kind) => Some(ObjectKey { kind, hash: r.hash }),
                None => {
                    let mut held = None;
                    let mut n = 0;
                    for &kind in crate::sync_stream::sync_kinds() {
                        if self.source.holds(kind, &r.hash)? {
                            n += 1;
                            held = Some(ObjectKey { kind, hash: r.hash });
                        }
                    }
                    held.filter(|_| n == 1)
                }
            };
            if let Some(c) = target {
                self.reach(c)?;
            }
        }
        if let Some(p) = record.proof() {
            self.reach(p)?;
        }
        self.nodes.insert(
            k,
            Node {
                children: Vec::new(),
                proof: None,
                len: 0,
                attached: false,
                dropped: false,
                needs: Vec::new(),
            },
        );
        Ok(())
    }

    /// The refusal of this walk's tag for reaching content that carried record `carried` names.
    /// A canon or view history names its root object's hash in the tag's place.
    fn carried_refusal(&self, carried: Hash) -> StreamError {
        let reader = self.source.reader;
        let read = &self.source.read;
        let err = |e| store_error(e, Some(self.root));
        if self.root.kind != kinds::TAG {
            return match reader.mode_in(read) {
                Ok(mode) => {
                    StreamError::carried_content(&self.root.hash.to_string(), carried, mode)
                }
                Err(e) => err(e),
            };
        }
        let name = match self.source.kind_raw(kinds::TAG, &self.root.hash) {
            Ok((raw, payload)) => match crate::codec::decode_bounded::<Tag>(raw, &payload) {
                Ok(t) => t.name,
                Err(e) => return StreamError::from_record(0, 0, &e).with_object(Some(self.root)),
            },
            Err(e) => return err(e),
        };
        match reader.mode_in(read) {
            Ok(mode) => StreamError::carried_content(&name, carried, mode),
            Err(e) => err(e),
        }
    }

    /// The key a link of record `from` names: its own kind, or for a kind-None link the one
    /// stored portable object of its hash.
    fn resolve(&self, from: ObjectKey, r: ObjectRef) -> Result<ObjectKey, StreamError> {
        if let Some(kind) = r.kind {
            return Ok(ObjectKey { kind, hash: r.hash });
        }
        let mut found = None;
        for &kind in crate::sync_stream::sync_kinds() {
            if self.source.holds(kind, &r.hash)? {
                if found.is_some() {
                    return Err(StreamError::bad_record(0, 0, Reason::AmbiguousObjectKind)
                        .with_object(Some(from)));
                }
                found = Some(ObjectKey { kind, hash: r.hash });
            }
        }
        // a link of any kind that names a foreign entry: never a tag's history (D-FK58A)
        if found.is_none() && self.source.holds(kinds::FOREIGN, &r.hash)? {
            return Err(outside_closure(ObjectKey {
                kind: kinds::FOREIGN,
                hash: r.hash,
            }));
        }
        // kind 0: no stored object of any kind has the hash
        Ok(found.unwrap_or(ObjectKey {
            kind: 0,
            hash: r.hash,
        }))
    }

    /// The indexed reverse attachments of record `k` (see the module docs); the answers that
    /// target it come from [`Walk::attach_answers`].
    fn attachments(&mut self, k: ObjectKey) -> Result<Vec<ObjectKey>, StreamError> {
        let mut out = Vec::new();
        let err = |e| store_error(e, Some(k));
        let read = &self.source.read;
        let end = self.source.end;
        match k.kind {
            kinds::LANDING | kinds::TAG => {
                // a canon history's tags bring their signatures, as the root tag of a tag
                // history does
                if k.kind == kinds::LANDING
                    || k == self.root
                    || self.purpose == StreamPurpose::CanonHistory
                {
                    let signatures = read
                        .signatures_before(&k.hash, crate::signature::MAX_PER_SUBJECT, end)
                        .map_err(err)?;
                    for g in signatures {
                        out.push(ObjectKey {
                            kind: kinds::SIGNATURE,
                            hash: g,
                        });
                    }
                }
                // a landing's sealed plan, which shares its batch: its chain and the answers it
                // names follow through its own links
                if k.kind == kinds::LANDING
                    && let Some((seal, _)) = read
                        .plan_seal(&k.hash)
                        .map_err(err)?
                        .filter(|(_, at)| *at < end)
                {
                    out.push(ObjectKey {
                        kind: kinds::PLAN,
                        hash: seal,
                    });
                }
                // an emitted landing's delta under `snapshot_delta` (D-7K4Z0): the landing does
                // not name it, so it follows as a reverse attachment and adds no prerequisite;
                // a known landing's delta is the receiver's, and an emitted landing with no
                // delta is refused, as the receiver would refuse it
                let held = self.known.contains(&k)
                    || self
                        .one
                        .as_ref()
                        .and_then(|o| o.held.as_ref())
                        .is_some_and(|h| h.contains(&k));
                if k.kind == kinds::LANDING && self.deltas && !held {
                    let Some(d) = self.source.snapshot_delta_of(&k.hash)? else {
                        if self.lenient {
                            return Ok(out);
                        }
                        return Err(crate::snapshot::stream_refusal(
                            crate::snapshot::FoldRefusal::MissingDelta { landing: k.hash },
                        ));
                    };
                    out.push(ObjectKey {
                        kind: kinds::SNAPSHOT_DELTA,
                        hash: d,
                    });
                }
                if k == self.root {
                    out.extend(self.relay_answer()?);
                }
            }
            kinds::CHANGE => {
                if let Some(r) = read.redaction_carrier(&k.hash).map_err(err)?
                    && self.source.holds(kinds::REDACTION, &r)?
                {
                    out.push(ObjectKey {
                        kind: kinds::REDACTION,
                        hash: r,
                    });
                }
            }
            _ => {}
        }
        if matches!(
            k.kind,
            kinds::BLOCK | kinds::CHANGE | kinds::BLOB_MANIFEST | kinds::BLOB_CHUNK
        ) {
            let read = &self.source.read;
            for request in read
                .redaction_requests_naming(k.kind, &k.hash)
                .map_err(err)?
            {
                if let Some((apply, at)) = read.redaction_applied(&request).map_err(err)?
                    && at < end
                {
                    out.push(ObjectKey {
                        kind: kinds::REDACTION_APPLY,
                        hash: apply,
                    });
                }
            }
        }
        Ok(out)
    }

    /// One pass over the answers before the end: each answer not met yet that targets a hash of
    /// `ask` joins the walk. Nothing else of an answer is kept, so an unrelated answer charges
    /// nothing to the closure's bounds.
    fn attach_answers(&mut self, ask: &HashSet<Hash>) -> Result<(), StreamError> {
        let (reader, read, end) = (self.source.reader, &self.source.read, self.source.end);
        let seen = &self.seen;
        let mut found: Vec<ObjectKey> = Vec::new();
        let mut failed: Option<StreamError> = None;
        let mut visit = |h: Hash| -> Result<(), StreamError> {
            let key = ObjectKey {
                kind: kinds::ANSWER,
                hash: h,
            };
            if seen.contains(&key) {
                return Ok(());
            }
            let Some(r @ StreamRecord::Present { .. }) = record_in(reader, read, end, key)? else {
                return Ok(());
            };
            let StreamRecord::Present { payload, .. } = &r else {
                unreachable!("a present record")
            };
            let a: Answer = crate::codec::decode_bounded(r.raw_kind(), payload)
                .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(key)))?;
            if a.targets.iter().any(|t| ask.contains(t)) {
                found
                    .try_reserve(1)
                    .map_err(|_| StreamError::allocation(None, 0))?;
                found.push(key);
            }
            Ok(())
        };
        reader.note_kind_walk();
        let walked = read.for_each_object_of(kinds::ANSWER, |h| {
            visit(h).map_err(|e| {
                failed = Some(e);
                StoreError::Refused("the closure's answer pass stopped".into())
            })
        });
        if let Some(e) = failed {
            return Err(e);
        }
        walked.map_err(|e| store_error(e, None))?;
        for key in found {
            self.reach(key)?;
        }
        Ok(())
    }

    /// One pass over the carried shapes before the end: each DISPUTE of a closure landing, each
    /// DISPUTE_RESOLUTION of a closure dispute, each CHECK_REQUEST whose subject names a closure
    /// change or proposal version, and each REVIEW of a closure check request joins the walk.
    /// Returns whether one joined.
    fn attach_carried(&mut self) -> Result<bool, StreamError> {
        // the one walk's skipped payload holds changes too ([`Walk::skipped_change`])
        let has = |w: &Self, kind: u8| {
            w.nodes.keys().any(|k| k.kind == kind)
                || w.one
                    .as_ref()
                    .is_some_and(|o| !o.spine.is_empty() && kind == kinds::CHANGE)
        };
        let mut joined = false;
        let passes: [(u8, &[u8]); 4] = [
            (kinds::DISPUTE, &[kinds::LANDING]),
            (kinds::DISPUTE_RESOLUTION, &[kinds::DISPUTE]),
            (kinds::CHECK_REQUEST, &[kinds::CHANGE, kinds::PROPOSAL]),
            (kinds::REVIEW, &[kinds::CHECK_REQUEST]),
        ];
        for (kind, triggers) in passes {
            if !triggers.iter().any(|t| has(self, *t)) {
                continue;
            }
            let (reader, read, end) = (self.source.reader, &self.source.read, self.source.end);
            let mut found: Vec<ObjectKey> = vec![];
            let mut failed: Option<StreamError> = None;
            let nodes = &self.nodes;
            let seen = &self.seen;
            let this = &*self;
            let mut visit = |h: Hash| -> Result<(), StreamError> {
                let key = ObjectKey { kind, hash: h };
                if seen.contains(&key) {
                    return Ok(());
                }
                let Some(r @ StreamRecord::Present { .. }) = record_in(reader, read, end, key)?
                else {
                    return Ok(());
                };
                let StreamRecord::Present { payload, .. } = &r else {
                    return Ok(());
                };
                let bad = |e: crate::bounded::RecordError| {
                    StreamError::from_record(0, 0, &e).with_object(Some(key))
                };
                let held = |kind: u8, hash: Hash| nodes.contains_key(&ObjectKey { kind, hash });
                let attach = match kind {
                    kinds::DISPUTE => {
                        let d: rdy_model::dispute::Dispute =
                            crate::codec::decode_bounded(r.raw_kind(), payload).map_err(bad)?;
                        held(kinds::LANDING, d.landing)
                    }
                    kinds::DISPUTE_RESOLUTION => {
                        let d: rdy_model::dispute::DisputeResolution =
                            crate::codec::decode_bounded(r.raw_kind(), payload).map_err(bad)?;
                        held(kinds::DISPUTE, d.dispute)
                    }
                    kinds::CHECK_REQUEST => {
                        let c: rdy_model::check_request::CheckRequest =
                            crate::codec::decode_bounded(r.raw_kind(), payload).map_err(bad)?;
                        let change = match c.subject.change {
                            Some(h) => held(kinds::CHANGE, h) || this.skipped_change(&h)?,
                            None => false,
                        };
                        change || c.subject.version.is_some_and(|h| held(kinds::PROPOSAL, h))
                    }
                    _ => {
                        let v: rdy_model::Review =
                            crate::codec::decode_bounded(r.raw_kind(), payload).map_err(bad)?;
                        matches!(v.subject, rdy_model::ReviewSubject::Check { request }
                            if held(kinds::CHECK_REQUEST, request))
                    }
                };
                if attach {
                    found.push(key);
                }
                Ok(())
            };
            reader.note_kind_walk();
            let walked = read.for_each_object_of(kind, |h| {
                visit(h).map_err(|e| {
                    failed = Some(e);
                    StoreError::Refused("the closure's carried pass stopped".into())
                })
            });
            if let Some(e) = failed {
                return Err(e);
            }
            walked.map_err(|e| store_error(e, None))?;
            for key in found {
                joined = true;
                self.reach(key)?;
            }
        }
        Ok(joined)
    }

    /// A canon history's pass over the stored tags before the end: each TAG that names a
    /// closure landing not asked yet joins the walk, with its answers and signatures through
    /// the other passes (D-KE83X). Returns whether one joined. Another purpose attaches none.
    fn attach_tags(&mut self) -> Result<bool, StreamError> {
        if self.purpose != StreamPurpose::CanonHistory {
            return Ok(false);
        }
        let ask: HashSet<Hash> = self
            .nodes
            .keys()
            .filter(|k| k.kind == kinds::LANDING)
            .map(|k| k.hash)
            .filter(|h| !self.tags_asked.contains(h))
            .collect();
        if ask.is_empty() {
            return Ok(false);
        }
        let (reader, read, end) = (self.source.reader, &self.source.read, self.source.end);
        let mut found: Vec<ObjectKey> = Vec::new();
        let mut failed: Option<StreamError> = None;
        let seen = &self.seen;
        let mut visit = |h: Hash| -> Result<(), StreamError> {
            let key = ObjectKey {
                kind: kinds::TAG,
                hash: h,
            };
            if seen.contains(&key) {
                return Ok(());
            }
            let Some(r @ StreamRecord::Present { .. }) = record_in(reader, read, end, key)? else {
                return Ok(());
            };
            let StreamRecord::Present { payload, .. } = &r else {
                return Ok(());
            };
            let t: Tag = crate::codec::decode_bounded(r.raw_kind(), payload)
                .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(key)))?;
            if ask.contains(&t.landing) {
                found.push(key);
            }
            Ok(())
        };
        reader.note_kind_walk();
        let walked = read.for_each_object_of(kinds::TAG, |h| {
            visit(h).map_err(|e| {
                failed = Some(e);
                StoreError::Refused("the closure's tag pass stopped".into())
            })
        });
        if let Some(e) = failed {
            return Err(e);
        }
        walked.map_err(|e| store_error(e, None))?;
        self.tags_asked.extend(ask);
        let joined = !found.is_empty();
        for k in found {
            self.reach(k)?;
        }
        Ok(joined)
    }

    /// The ANSWER that the ref `answer/tag:<root name>` names, when it has act Tag and that item
    /// and lies before the end (O11). Only a tag history's root has one.
    fn relay_answer(&mut self) -> Result<Option<ObjectKey>, StreamError> {
        let root = self.root;
        if root.kind != kinds::TAG {
            return Ok(None);
        }
        let Some(r @ StreamRecord::Present { .. }) = self.source.record(root)? else {
            return Ok(None);
        };
        let StreamRecord::Present { payload, .. } = &r else {
            unreachable!("a present record")
        };
        let tag: Tag = crate::codec::decode_bounded(r.raw_kind(), payload)
            .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(root)))?;
        let item = format!("tag:{}", tag.name);
        let Some((h, a)) = self
            .relay_answer_of(&item)
            .map_err(|e| store_error(e, Some(root)))?
        else {
            return Ok(None);
        };
        if a.act != AnswerAct::Tag || a.item != item || !self.source.holds(kinds::ANSWER, &h)? {
            return Ok(None);
        }
        Ok(Some(ObjectKey {
            kind: kinds::ANSWER,
            hash: h,
        }))
    }

    /// [`StoreReader::answer_of`] in the walk's read: the answer the ref `answer/<item>` names.
    fn relay_answer_of(&self, item: &str) -> Result<Option<(Hash, Answer)>, StoreError> {
        let name = crate::answer::answer_ref(item);
        let Some(v) = self.source.read.get_ref(&name)? else {
            return Ok(None);
        };
        let h = crate::index::hash_from(&v, &format!("answer ref {name:?}"))?;
        let (raw, payload) = self.source.kind_raw(kinds::ANSWER, &h)?;
        Ok(Some((h, crate::codec::decode_record(raw, &payload)?)))
    }
}
