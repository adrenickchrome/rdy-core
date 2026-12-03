//! A checked render source without a store (hub r-7GS51: a stream render "with no store open";
//! D-D2NPN: "verify-on-receive"; D-48NYM, D-0VCQ5, D-KDFZ3). [`RenderSource::read`] copies one
//! tag history stream to one anonymous scratch file, checks it as a take checks an upload with
//! nothing held, and then answers the reads a publication makes ([`PublicationSource`]) from
//! that file: the tagged state, the profile fields of the supplied effective pack, and the
//! blobs of the selected figures. It reads no working directory, config or project, and creates
//! no `.rdy`, FORMAT, segment or index file. Nothing outlives it: the scratch file closes when
//! the source drops, on success, on a refusal and on an early output failure alike.
//!
//! # What the read checks before anything selects
//!
//! 1. The render inputs (`render_inputs::validate_inputs`).
//! 2. The stream's bytes as they are copied: at most `MAX_STREAM_BYTES`; one byte more is
//!    refused once it is read, and never kept.
//! 3. The stream whole (`rdy_store::stream_source::CheckedStream::open`): the batch rules of
//!    `sync_stream::check_batch` (the purpose `tag_history`, one root TAG, framing, hashes,
//!    bounded records, record rules, trailer, end of file, order, the 1,000,000 records and
//!    edges and the 100,000 history depth), then the take's completeness checks with nothing
//!    held: no prerequisite (a valid nonempty list is E_UNRESOLVED_REF for its first key), every
//!    record in the root's closure, every removal proof valid and every dropped record proved;
//!    and the take's step 7: a present change that embeds an approved block version and that
//!    no approval covers is the take's own E_REDACTION_STALE.
//! 4. The root's name: the take's 1,048,576-byte bound, then the version parser.
//! 5. The take's structural and snapshot checks ([`check_snapshots`]): each record's local
//!    limits and chunk lengths, the landing and chain rules, every signature, and every
//!    landing's snapshot within the Publications limits. No historical approval is judged
//!    again, and no block is checked against the current pack or gate.
//!
//! Then the root's state is materialized (a removed block reads as its approved residue's stub,
//! with its original version hash) and the tag's redaction marker is read ([`tag_is_redacted`]).
//!
//! [`RenderSource::read_rooted`] reads one canon history stream rooted at a landing, with
//! nothing known, for a scope render request (D-CST6K): its header must name that landing as
//! its root, the closure is the landing's, step 4 has no name to check, the chain rules hold on
//! the landing's chain, and the state and the redaction marker are the landing's own.
//!
//! [`RenderSource::open_view`] reads one view history stream rooted at a view op, with nothing
//! known (D-V9RF5): its header must name that op as its root, the closure is the op's, the
//! chain rules hold on the chain of the view's base at the op, and the view at the op (its base
//! and included changes) is read from the stream's op chain. The source does not merge: its
//! state is the base landing's snapshot with each row of the caller's state list applied
//! ([`ViewStream::into_source`]), and its redaction marker reads the base landing's chain and
//! the included changes ([`view_is_redacted`]).
//! A removed blob yields its removal request, never stale bytes; a present blob's bytes are read
//! from the scratch file only when a caller asks for them, checked chunk by chunk.
use crate::Materialized;
use crate::error::{E_IO, RdyError};
use crate::publication::{
    self, BlockCharge, PublicationSource, SnapshotBudget, SnapshotTally, check_snapshot_limits,
    check_snapshot_rows, check_snapshot_shape,
};
use crate::read_state::ReadState;
use crate::render_inputs::{RenderInputs, validate_inputs};
use crate::signature_check::{
    CheckContext, STATEMENT_FOREIGN_REPO, STATEMENT_MATCH, SignatureSubject, check_signature,
};
use crate::stream_error::{Reason, StreamError, to_rdy};
use crate::version::parse_version;
use rdy_model::redaction::{RedactionApply, RedactionResidue};
use rdy_model::signature::Signature;
use rdy_model::{
    Answer, Block, BlockId, Change, Hash, LandingRecord, Op, Proposal, RepoId, StateSnapshot,
};
use rdy_schema::Pack;
use rdy_store::check_holder;
use rdy_store::format::StoreFeatures;
use rdy_store::hub_canon::{ViewAtOp, view_at_op};
use rdy_store::kinds::{self, BlobManifest};
use rdy_store::object_refs::ObjectKey;
use rdy_store::snapshot::{
    CacheTag, MapCache, RecordSnapshots, check_snapshot_chains, read_landing_snapshot,
};
use rdy_store::stream_error::LIMIT_TOTAL_BYTES;
pub use rdy_store::stream_source::RootedFacts;
use rdy_store::stream_source::{CheckedStream, RootedError};
use rdy_store::sync_proof::ObjectSource;
pub use rdy_store::sync_stream::MAX_STREAM_BYTES;
use rdy_store::sync_stream::StreamRecord;
use rdy_store::take_batch::{UploadFacts, UploadTarget, check_input_bounds};
use rdy_store::view::ViewOp;
use rdy_store::{StoreError, StoreReader};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::sync::Arc;

/// The scratch file a render copies its stream to: any readable, writable, seekable file that
/// may move to another thread with its source.
pub trait ScratchFile: Read + Write + Seek + Send {}

impl<T: Read + Write + Seek + Send> ScratchFile for T {}

/// The bytes one copy step moves.
const COPY_BUFFER: usize = 64 * 1024;

/// E_IO: the render scratch file could not be made, written or read.
fn scratch_error() -> RdyError {
    RdyError::new(
        E_IO,
        "the render scratch file could not be used",
        "check the temporary directory and available disk space",
    )
}

/// A stream error as the engine's, a read of the scratch file that failed as the scratch error.
fn from_stream(e: StreamError) -> RdyError {
    if e.code == E_IO {
        return scratch_error();
    }
    to_rdy(e)
}

/// An engine error of a check that read the scratch file: an I/O failure (the only I/O a
/// render does after the copy is a scratch read) is the scratch error.
fn scratch_io(e: RdyError) -> RdyError {
    if e.code == E_IO { scratch_error() } else { e }
}

/// One checked history stream, read from its scratch file, with the render inputs the caller
/// supplied: the root's state, its redaction marker and the publication reads. `F` is what the
/// checks found: a tag history's [`UploadFacts`] ([`RenderSource::read`]), or a canon history's
/// [`RootedFacts`] ([`RenderSource::read_rooted`]).
pub struct RenderSource<F = UploadFacts> {
    stream: CheckedStream<Box<dyn ScratchFile>, F>,
    materialized: Materialized,
    inputs: RenderInputs,
    tag_redacted: bool,
}

impl<F> std::fmt::Debug for RenderSource<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderSource")
            .field("blocks", &self.materialized.len())
            .field("tag_redacted", &self.tag_redacted)
            .finish_non_exhaustive()
    }
}

impl RenderSource<RootedFacts> {
    /// The canon history stream `input`, rooted at `landing` with nothing known, rendered with
    /// `inputs`, through one anonymous temporary file: the checks of [`RenderSource::read`],
    /// with the landing as the root. A stream whose header is not a canon history rooted at
    /// `landing` is `wrong_root` of the root its header names, before any object record is
    /// checked. The redaction marker reads the landing's own history.
    pub fn read_rooted(
        mut input: impl Read,
        inputs: RenderInputs,
        landing: Hash,
        wrong_root: impl FnOnce(Hash) -> RdyError,
    ) -> Result<RenderSource<RootedFacts>, RdyError> {
        validate_inputs(&inputs)?;
        let mut file: Box<dyn ScratchFile> =
            Box::new(tempfile::tempfile().map_err(|_| scratch_error())?);
        copy(&mut input, &mut *file)?;
        let stream = match CheckedStream::open_rooted(file, landing) {
            Ok(s) => s,
            Err(RootedError::Root(found)) => return Err(wrong_root(found.hash)),
            Err(RootedError::Stream(e)) => return Err(from_stream(e)),
        };
        // the take's step 7: a change that keeps removed content readable needs its approval
        if let Some(h) = stream.uncovered_change() {
            return Err(crate::stream_take::uncovered_change(h));
        }
        // a record read again from the scratch file that fails is the scratch error
        check_rooted_snapshots(&mut &stream, stream.facts()).map_err(scratch_io)?;
        let (snapshot, blocks) = stream.materialize_root().map_err(from_stream)?;
        let tag_redacted = tag_is_redacted(&mut StreamHistory(&stream), landing, &inputs.pack)?;
        Ok(RenderSource {
            stream,
            materialized: Materialized::build(snapshot, blocks),
            inputs,
            tag_redacted,
        })
    }
}

/// One checked view history stream rooted at a view op (D-V9RF5), before its state list
/// applies: the view at the op, as the stream's op chain gives it, and the blocks that its
/// included changes touch.
pub struct ViewStream {
    stream: CheckedStream<Box<dyn ScratchFile>, RootedFacts>,
    view: ViewAtOp,
    touched: BTreeSet<BlockId>,
    inputs: RenderInputs,
}

impl std::fmt::Debug for ViewStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewStream")
            .field("view", &self.view)
            .field("touched", &self.touched.len())
            .finish_non_exhaustive()
    }
}

impl RenderSource<RootedFacts> {
    /// The view history stream `input`, rooted at the view op `op` with nothing known, to be
    /// rendered with `inputs`, through one anonymous temporary file: the checks of
    /// [`RenderSource::read_rooted`], with the op as the root. A stream whose header is not a
    /// view history rooted at `op` is `wrong_root` of the root its header names, before any
    /// object record is checked. The chain rules hold on the chain of the view's base at the op;
    /// each included change is read to find the blocks it touches.
    pub fn open_view(
        mut input: impl Read,
        inputs: RenderInputs,
        op: Hash,
        wrong_root: impl FnOnce(Hash) -> RdyError,
    ) -> Result<ViewStream, RdyError> {
        validate_inputs(&inputs)?;
        let mut file: Box<dyn ScratchFile> =
            Box::new(tempfile::tempfile().map_err(|_| scratch_error())?);
        copy(&mut input, &mut *file)?;
        let stream = match CheckedStream::open_view_rooted(file, op) {
            Ok(s) => s,
            Err(RootedError::Root(found)) => return Err(wrong_root(found.hash)),
            Err(RootedError::Stream(e)) => return Err(from_stream(e)),
        };
        // the take's step 7: a change that keeps removed content readable needs its approval
        if let Some(h) = stream.uncovered_change() {
            return Err(crate::stream_take::uncovered_change(h));
        }
        let view = stream_view_at(&stream, op)?;
        // a record read again from the scratch file that fails is the scratch error
        check_view_snapshots(&mut &stream, stream.facts(), view.base).map_err(scratch_io)?;
        let mut touched: BTreeSet<BlockId> = BTreeSet::new();
        let mut history = StreamHistory(&stream);
        for c in &view.included {
            for op in &history.change(*c)?.ops {
                touched.insert(op.block_id().clone());
            }
        }
        Ok(ViewStream {
            stream,
            view,
            touched,
            inputs,
        })
    }
}

impl ViewStream {
    /// The name of the view whose op roots the stream.
    pub fn name(&self) -> &str {
        &self.view.name
    }

    /// The view's base landing at the op; None for a view with no base.
    pub fn base(&self) -> Option<Hash> {
        self.view.base
    }

    /// The blocks that the changes the view includes at the op touch, in id order.
    pub fn touched(&self) -> &BTreeSet<BlockId> {
        &self.touched
    }

    /// Whether the stream holds block version `version`.
    pub fn holds_version(&self, version: &Hash) -> bool {
        self.stream.holds_version(version)
    }

    /// The source of the view's state at the op: the base landing's snapshot with each row of
    /// `rows` applied (a version sets its block, none removes it), with no merge (D-V9RF5). The
    /// caller has checked the rows against [`ViewStream::touched`] and
    /// [`ViewStream::holds_version`]. The redaction marker reads the base landing's chain and the
    /// included changes ([`view_is_redacted`]).
    pub fn into_source(
        self,
        rows: &BTreeMap<BlockId, Option<Hash>>,
    ) -> Result<RenderSource<RootedFacts>, RdyError> {
        let (snapshot, blocks) = self
            .stream
            .materialize_rows(self.view.base, rows)
            .map_err(from_stream)?;
        let tag_redacted = view_is_redacted(
            &mut StreamHistory(&self.stream),
            self.view.base,
            &self.view.included,
            &self.inputs.pack,
        )?;
        Ok(RenderSource {
            stream: self.stream,
            materialized: Materialized::build(snapshot, blocks),
            inputs: self.inputs,
            tag_redacted,
        })
    }
}

/// The view at op `op` of a checked view history stream, read from the stream's ops alone
/// ([`view_at_op`]).
fn stream_view_at<R: Read + Seek, F>(
    stream: &CheckedStream<R, F>,
    op: Hash,
) -> Result<ViewAtOp, RdyError> {
    let mut failed: Option<StreamError> = None;
    let found = view_at_op(&op, &mut |h| {
        let key = ObjectKey {
            kind: kinds::VIEW_OP,
            hash: *h,
        };
        stream.typed::<ViewOp>(key).map_err(|e| {
            failed = Some(e);
            StoreError::NotFound(*h)
        })
    });
    if let Some(e) = failed {
        return Err(from_stream(e));
    }
    found.map_err(RdyError::from)
}

impl RenderSource {
    /// The stream `input`, rendered with `inputs`, through one anonymous temporary file (see the
    /// module docs).
    pub fn read(input: impl Read, inputs: RenderInputs) -> Result<RenderSource, RdyError> {
        RenderSource::read_with(input, inputs, &mut || {
            Ok(Box::new(tempfile::tempfile()?) as Box<dyn ScratchFile>)
        })
    }

    /// [`RenderSource::read`] through the scratch file `scratch` makes, once, after the inputs
    /// are checked. The source owns that file and drops it with itself, or before it returns a
    /// refusal.
    pub fn read_with(
        mut input: impl Read,
        inputs: RenderInputs,
        scratch: &mut dyn FnMut() -> io::Result<Box<dyn ScratchFile>>,
    ) -> Result<RenderSource, RdyError> {
        validate_inputs(&inputs)?;
        let mut file = scratch().map_err(|_| scratch_error())?;
        copy(&mut input, &mut *file)?;
        let stream = CheckedStream::open(file).map_err(from_stream)?;
        // the take's step 7: a change that keeps removed content readable needs its approval
        if let Some(h) = stream.uncovered_change() {
            return Err(crate::stream_take::uncovered_change(h));
        }
        let facts = stream.facts();
        // the root's name: the take's bound, then the version parser
        check_input_bounds(
            1,
            &UploadTarget {
                tag: facts.root.name.clone(),
                landing: facts.root.landing,
            },
        )
        .map_err(to_rdy)?;
        parse_version(&facts.root.name)?;
        // a record read again from the scratch file that fails is the scratch error
        check_snapshots(&NothingHeld, &mut &stream, facts, None).map_err(scratch_io)?;
        let (snapshot, blocks) = stream.materialize_tag().map_err(from_stream)?;
        let landing = facts.root.landing;
        let tag_redacted = tag_is_redacted(&mut StreamHistory(&stream), landing, &inputs.pack)?;
        Ok(RenderSource {
            stream,
            materialized: Materialized::build(snapshot, blocks),
            inputs,
            tag_redacted,
        })
    }
}

impl<F> RenderSource<F> {
    /// What the checks found: the repo, the root (a tag history's root tag), every key and the
    /// relay answers.
    pub fn facts(&self) -> &F {
        self.stream.facts()
    }

    /// The root's state: its snapshot and blocks, a removed block as its stub.
    pub fn materialized(&self) -> &Materialized {
        &self.materialized
    }

    /// The render inputs the caller supplied, checked.
    pub fn inputs(&self) -> &RenderInputs {
        &self.inputs
    }

    /// Whether the root's history holds content an approved removal removed
    /// ([`tag_is_redacted`] over the stream, with the supplied effective pack).
    pub fn tag_redacted(&self) -> bool {
        self.tag_redacted
    }

    /// The one removal walk of blob `h`: the manifest's mark, then each chunk's. `step` answers
    /// each request and may break the walk.
    fn walk(
        &self,
        h: &Hash,
        step: &mut dyn FnMut(Hash) -> Result<ControlFlow<()>, RdyError>,
    ) -> Result<(), RdyError> {
        let manifest_key = ObjectKey {
            kind: kinds::BLOB_MANIFEST,
            hash: *h,
        };
        if !self.stream.holds(&manifest_key) {
            return Ok(());
        }
        if let Some(request) = self.stream.redaction_of(&manifest_key)
            && step(request)?.is_break()
        {
            return Ok(());
        }
        let Some(manifest) = self.stored_manifest(h)? else {
            return Ok(());
        };
        for c in &manifest.chunks {
            let chunk = ObjectKey {
                kind: kinds::BLOB_CHUNK,
                hash: *c,
            };
            if let Some(request) = self.stream.redaction_of(&chunk)
                && step(request)?.is_break()
            {
                break;
            }
        }
        Ok(())
    }

    /// The manifest of blob `h` the stream holds, whatever removal marks it.
    fn stored_manifest(&self, h: &Hash) -> Result<Option<BlobManifest>, RdyError> {
        self.stream
            .typed(ObjectKey {
                kind: kinds::BLOB_MANIFEST,
                hash: *h,
            })
            .map_err(from_stream)
    }
}

/// Copies `input` to `out` while counting its bytes: one byte past `MAX_STREAM_BYTES` is
/// refused once it is read, and never written. Then `out` is rewound.
fn copy(input: &mut dyn Read, out: &mut dyn ScratchFile) -> Result<(), RdyError> {
    let mut buf = vec![0u8; COPY_BUFFER];
    let mut total: u64 = 0;
    loop {
        // at most one byte past the bound is ever read
        let room = (MAX_STREAM_BYTES + 1 - total).min(COPY_BUFFER as u64) as usize;
        let n = match input.read(&mut buf[..room]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(to_rdy(StreamError::io(None, total, &e))),
        };
        total += n as u64;
        if total > MAX_STREAM_BYTES {
            return Err(to_rdy(StreamError::limit(None, 0, LIMIT_TOTAL_BYTES)));
        }
        out.write_all(&buf[..n]).map_err(|_| scratch_error())?;
    }
    out.flush().map_err(|_| scratch_error())?;
    out.seek(SeekFrom::Start(0)).map_err(|_| scratch_error())?;
    Ok(())
}

impl<F> PublicationSource for RenderSource<F> {
    fn pack(&self) -> &Pack {
        &self.inputs.pack
    }

    fn title(&self) -> &str {
        &self.inputs.title
    }

    fn description(&self) -> Option<&str> {
        self.inputs.description.as_deref()
    }

    fn manifest(&self, blob: &Hash) -> Result<Option<BlobManifest>, RdyError> {
        self.stored_manifest(blob)
    }

    fn blob_available(&self, blob: &Hash) -> Result<bool, RdyError> {
        if self.stored_manifest(blob)?.is_none() {
            return Ok(false);
        }
        Ok(self.removed_blob(blob)?.is_none())
    }

    fn blob(&self, blob: &Hash) -> Result<Vec<u8>, RdyError> {
        if let Some(request) = self.removed_blob(blob)? {
            return Err(StoreError::Redacted { request }.into());
        }
        let m = self
            .stored_manifest(blob)?
            .ok_or(StoreError::NotFound(*blob))?;
        let l = publication::limits();
        if m.len > l.blob {
            return Err(publication::limit("blob", l.blob, "bytes"));
        }
        let mut out = Vec::new();
        out.try_reserve_exact(m.len as usize)
            .map_err(|_| to_rdy(StreamError::allocation(None, 0)))?;
        let mut left = m.len;
        for c in &m.chunks {
            let key = ObjectKey {
                kind: kinds::BLOB_CHUNK,
                hash: *c,
            };
            let bytes = match self.stream.read(key).map_err(from_stream)? {
                Some(StreamRecord::Present { payload, .. }) => payload,
                _ => return Err(StoreError::NotFound(*c).into()),
            };
            left = rdy_store::check_chunk_len(blob, left, bytes.len() as u64)?;
            out.extend_from_slice(&bytes);
        }
        Ok(out)
    }

    fn removed_blob(&self, blob: &Hash) -> Result<Option<Hash>, RdyError> {
        let mut first = None;
        self.walk(blob, &mut |request| {
            first = Some(request);
            Ok(ControlFlow::Break(()))
        })?;
        Ok(first)
    }

    fn visit_blob_redactions(
        &self,
        blob: &Hash,
        visit: &mut dyn FnMut(Hash) -> Result<(), RdyError>,
    ) -> Result<(), RdyError> {
        self.walk(blob, &mut |request| {
            visit(request)?;
            Ok(ControlFlow::Continue(()))
        })
    }
}

// ---------------------------------------------------------------------------------------------
// the tag's redaction marker

/// What the redaction marker of one tag reads: its landings, the original records of the
/// changes they carry, which objects an approved removal removed, and blob manifests.
pub trait TagHistorySource {
    /// Landing `h`.
    fn landing(&mut self, h: Hash) -> Result<LandingRecord, RdyError>;
    /// Change `h` as it was recorded, not a read projection. A caller asks
    /// [`TagHistorySource::removed`] first: a removed change has no record to give.
    fn change(&mut self, h: Hash) -> Result<Change, RdyError>;
    /// Whether an approved removal removed the object of `kind` with hash `h`, or names it (a
    /// block version, a blob manifest).
    fn removed(&mut self, kind: u8, h: Hash) -> Result<bool, RdyError>;
    /// The manifest of blob `h`, None for a blob the source lacks.
    fn manifest(&mut self, h: Hash) -> Result<Option<BlobManifest>, RdyError>;
}

/// Whether the history of the tag at landing `landing` holds content an approved removal
/// removed: the rule of a project's version marker (`VersionInfo::redacted`), read from one tag
/// with no canon. The walk follows only `landing` and its `prev` chain, within the holder
/// check's bounds (a landing met twice, or more than 100,000 landings, refuses). It is true when
/// a landing of the chain carries a removed change; or a change whose Create or Update writes a
/// block whose original version hash is removed; or such a block of a type with the asset trait
/// of `pack` whose `blob` field parses as a hash that names a removed manifest, or a manifest
/// with a removed chunk. A Delete writes no version; a `blob` field of any other type is plain
/// text; a manifest the source lacks marks nothing. False only after the whole chain is read.
pub fn tag_is_redacted(
    source: &mut dyn TagHistorySource,
    landing: Hash,
    pack: &Pack,
) -> Result<bool, RdyError> {
    let head = ObjectKey {
        kind: kinds::LANDING,
        hash: landing,
    };
    let chain = check_holder::tag_chain_with(&landing, &mut |h| {
        source.landing(*h).map(Arc::new).map_err(Rule::Other)
    })
    .map_err(|e| e.into_rdy(head))?;
    let mut blobs: HashSet<Hash> = HashSet::new();
    for (_, rec) in &chain {
        for c in &rec.changes {
            if change_is_redacted(source, *c, pack, &mut blobs)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The redaction marker of a pushed view at an op (D-V9RF5): [`tag_is_redacted`] of the view's
/// base landing `base` (none for a view with no base), or a change of `included` that the same
/// rule marks. False only after the base's chain and every included change are read.
pub fn view_is_redacted(
    source: &mut dyn TagHistorySource,
    base: Option<Hash>,
    included: &[Hash],
    pack: &Pack,
) -> Result<bool, RdyError> {
    if let Some(base) = base
        && tag_is_redacted(source, base, pack)?
    {
        return Ok(true);
    }
    let mut blobs: HashSet<Hash> = HashSet::new();
    for c in included {
        if change_is_redacted(source, *c, pack, &mut blobs)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether change `c` marks its history redacted ([`tag_is_redacted`]'s rule for one change):
/// `blobs` holds the blobs already read, each read once.
fn change_is_redacted(
    source: &mut dyn TagHistorySource,
    c: Hash,
    pack: &Pack,
    blobs: &mut HashSet<Hash>,
) -> Result<bool, RdyError> {
    if source.removed(kinds::CHANGE, c)? {
        return Ok(true);
    }
    let change = source.change(c)?;
    for op in &change.ops {
        let (Op::Create { block } | Op::Update { block, .. }) = op else {
            continue;
        };
        if source.removed(kinds::BLOCK, block.version_hash())? {
            return Ok(true);
        }
        // only an asset's `blob` and `dark_blob` fields name a blob; on any other type they
        // are plain text
        if !pack.is_asset(&block.block_type) {
            continue;
        }
        for field in rdy_schema::ASSET_BLOB_FIELDS {
            let Some(h) = block.field_str(field).and_then(|s| s.parse::<Hash>().ok()) else {
                continue;
            };
            if !blobs.insert(h) {
                continue;
            }
            if source.removed(kinds::BLOB_MANIFEST, h)? {
                return Ok(true);
            }
            let Some(m) = source.manifest(h)? else {
                continue;
            };
            for chunk in &m.chunks {
                if source.removed(kinds::BLOB_CHUNK, *chunk)? {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// The tag history of one checked stream.
struct StreamHistory<'a, R: Read + Seek, F>(&'a CheckedStream<R, F>);

impl<R: Read + Seek, F> TagHistorySource for StreamHistory<'_, R, F> {
    fn landing(&mut self, h: Hash) -> Result<LandingRecord, RdyError> {
        let key = ObjectKey {
            kind: kinds::LANDING,
            hash: h,
        };
        self.0
            .typed(key)
            .map_err(from_stream)?
            .ok_or_else(|| to_rdy(StreamError::unresolved(0, 0, key)))
    }

    fn change(&mut self, h: Hash) -> Result<Change, RdyError> {
        let key = ObjectKey {
            kind: kinds::CHANGE,
            hash: h,
        };
        match self.0.read(key).map_err(from_stream)? {
            Some(r @ StreamRecord::Present { .. }) => decode(&r, key),
            Some(StreamRecord::Dropped { .. }) => match self.0.redaction_of(&key) {
                Some(request) => Err(StoreError::Redacted { request }.into()),
                None => Err(to_rdy(StreamError::unresolved(0, 0, key))),
            },
            None => Err(to_rdy(StreamError::unresolved(0, 0, key))),
        }
    }

    fn removed(&mut self, kind: u8, h: Hash) -> Result<bool, RdyError> {
        Ok(self.0.redaction_of(&ObjectKey { kind, hash: h }).is_some())
    }

    fn manifest(&mut self, h: Hash) -> Result<Option<BlobManifest>, RdyError> {
        self.0
            .typed(ObjectKey {
                kind: kinds::BLOB_MANIFEST,
                hash: h,
            })
            .map_err(from_stream)
    }
}

impl<F> TagHistorySource for RenderSource<F> {
    fn landing(&mut self, h: Hash) -> Result<LandingRecord, RdyError> {
        StreamHistory(&self.stream).landing(h)
    }

    fn change(&mut self, h: Hash) -> Result<Change, RdyError> {
        StreamHistory(&self.stream).change(h)
    }

    fn removed(&mut self, kind: u8, h: Hash) -> Result<bool, RdyError> {
        StreamHistory(&self.stream).removed(kind, h)
    }

    fn manifest(&mut self, h: Hash) -> Result<Option<BlobManifest>, RdyError> {
        StreamHistory(&self.stream).manifest(h)
    }
}

/// The tag history of one published store state, read through its captured reader: a project's
/// or a holder's (which has no canon).
pub struct ReadTagHistorySource<'a> {
    read: &'a ReadState,
}

impl<'a> ReadTagHistorySource<'a> {
    pub fn new(read: &'a ReadState) -> ReadTagHistorySource<'a> {
        ReadTagHistorySource { read }
    }
}

impl TagHistorySource for ReadTagHistorySource<'_> {
    fn landing(&mut self, h: Hash) -> Result<LandingRecord, RdyError> {
        Ok(self.read.reader().landing(&h)?)
    }

    fn change(&mut self, h: Hash) -> Result<Change, RdyError> {
        Ok(self.read.reader().get_typed(kinds::CHANGE, &h)?)
    }

    fn removed(&mut self, kind: u8, h: Hash) -> Result<bool, RdyError> {
        Ok(self.read.reader().redaction_of(kind, &h)?.is_some())
    }

    fn manifest(&mut self, h: Hash) -> Result<Option<BlobManifest>, RdyError> {
        match self.read.reader().get_typed(kinds::BLOB_MANIFEST, &h) {
            Ok(m) => Ok(Some(m)),
            Err(StoreError::NotFound(_) | StoreError::Redacted { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// the structural and snapshot checks a take and a render share

/// What a receiver holds already: a holder's store for a take, nothing for a render. A held
/// record was checked when it was taken, so the checks skip it.
pub(crate) trait Held {
    /// Whether the receiver holds an object of `key`.
    fn holds(&self, key: &ObjectKey) -> Result<bool, StoreError>;
    /// The value of the receiver's `answer/tag-object:<tag>` ref, if any.
    fn tag_answer(&self, tag: &Hash) -> Result<Option<Vec<u8>>, StoreError>;
    /// The approved removal request of the receiver that removes or names the object `key`
    /// (`StoreReader::redaction_of`), if any.
    fn redaction_of(&self, key: &ObjectKey) -> Result<Option<Hash>, StoreError>;
    /// The view of the receiver's proposal version `h`, if it holds one.
    fn proposal_view(&self, h: &Hash) -> Result<Option<String>, StoreError>;
}

impl Held for StoreReader {
    fn holds(&self, key: &ObjectKey) -> Result<bool, StoreError> {
        self.has_kind(key.kind, &key.hash)
    }

    fn tag_answer(&self, tag: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.get_ref(&rdy_store::holder::answer_tag_object_ref(tag))
    }

    fn redaction_of(&self, key: &ObjectKey) -> Result<Option<Hash>, StoreError> {
        StoreReader::redaction_of(self, key.kind, &key.hash)
    }

    fn proposal_view(&self, h: &Hash) -> Result<Option<String>, StoreError> {
        if !self.has_kind(kinds::PROPOSAL, h)? {
            return Ok(None);
        }
        Ok(Some(self.proposal(h)?.view))
    }
}

/// A receiver that holds nothing: a render.
pub(crate) struct NothingHeld;

impl Held for NothingHeld {
    fn holds(&self, _: &ObjectKey) -> Result<bool, StoreError> {
        Ok(false)
    }

    fn tag_answer(&self, _: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(None)
    }

    fn redaction_of(&self, _: &ObjectKey) -> Result<Option<Hash>, StoreError> {
        Ok(None)
    }

    fn proposal_view(&self, _: &Hash) -> Result<Option<String>, StoreError> {
        Ok(None)
    }
}

/// The structural and snapshot checks of every record of `facts` that `held` does not hold,
/// read through `source` (a take's union and holder, or a checked stream), in the take's order:
/// each new block's and blob manifest's local limits and chunk lengths, each new landing's
/// fields and the root tag's chain rules, each new signature, then each new landing's snapshot
/// within the Publications limits. A record that breaks a structural rule is E_BAD_RECORD with
/// the holder fsck's own text.
///
/// With `keep`, a landing hash, the snapshot of that landing is returned as the check built it
/// when the check reads it (the landing is not held): see [`CheckedSnapshot`].
pub(crate) fn check_snapshots(
    held: &dyn Held,
    source: &mut dyn ObjectSource,
    facts: &UploadFacts,
    keep: Option<Hash>,
) -> Result<Option<CheckedSnapshot>, RdyError> {
    let facts = Checks {
        repo_id: facts.repo_id,
        objects: &facts.objects,
        relay_answers: &facts.relay_answers,
        features: &facts.features,
        head: Some(facts.root.landing),
        refname: format!("{}{}", rdy_store::holder::TAG_REF, facts.root.name),
    };
    check_all(held, source, &facts, keep)
}

/// [`check_snapshots`] of a canon history stream rooted at a landing, with nothing held: the
/// chain rules hold on the root landing's chain, named `landing:<hash>` in their refusals.
fn check_rooted_snapshots(
    source: &mut dyn ObjectSource,
    facts: &RootedFacts,
) -> Result<(), RdyError> {
    let facts = Checks {
        repo_id: facts.repo_id,
        objects: &facts.objects,
        relay_answers: &facts.relay_answers,
        features: &facts.features,
        head: Some(facts.root.hash),
        refname: format!("landing:{}", facts.root.hash),
    };
    check_all(&NothingHeld, source, &facts, None).map(|_| ())
}

/// [`check_snapshots`] of a view history stream rooted at a view op, with nothing held: the
/// chain rules hold on the chain of the view's base `base` at the op, named `landing:<hash>` in
/// their refusals; a view with no base has no chain to check.
fn check_view_snapshots(
    source: &mut dyn ObjectSource,
    facts: &RootedFacts,
    base: Option<Hash>,
) -> Result<(), RdyError> {
    let facts = Checks {
        repo_id: facts.repo_id,
        objects: &facts.objects,
        relay_answers: &facts.relay_answers,
        features: &facts.features,
        head: base,
        refname: base.map(|b| format!("landing:{b}")).unwrap_or_default(),
    };
    check_all(&NothingHeld, source, &facts, None).map(|_| ())
}

/// What the structural and snapshot checks read of the records to check: the repo, every key
/// (sorted), the relay answers, the header's features, and the one chain whose rules hold (its
/// head landing, none for no chain, and the name its refusals give it).
struct Checks<'a> {
    repo_id: RepoId,
    objects: &'a [ObjectKey],
    relay_answers: &'a BTreeMap<Hash, Hash>,
    features: &'a StoreFeatures,
    head: Option<Hash>,
    refname: String,
}

/// The checks of [`check_snapshots`], in the take's order.
fn check_all(
    held: &dyn Held,
    source: &mut dyn ObjectSource,
    facts: &Checks<'_>,
    keep: Option<Hash>,
) -> Result<Option<CheckedSnapshot>, RdyError> {
    check_records(held, source, facts)?;
    check_landing_rules(held, source, facts)?;
    check_signatures(held, source, facts)?;
    check_landings(held, source, facts, keep)
}

/// SIG's check of every signature of the upload that the receiver does not hold, as the
/// holder's fsck checks it once the take is sealed: against its subject read from the source,
/// and a relayed tag's relay answer as the take names it (`UploadFacts::relay_answers`, else the
/// one the receiver names), with no fork lineage and no trust file. A valid signature by a key
/// no trust file names is accepted (trust is not judged here), and so is one that names another
/// project (`foreign_repo`, ruling task-13). An invalid one is E_SIG_INVALID, and a valid one
/// that does not cover its subject E_SIG_OBJECT_MISMATCH.
fn check_signatures(
    held: &dyn Held,
    source: &mut dyn ObjectSource,
    facts: &Checks<'_>,
) -> Result<(), RdyError> {
    let in_union = |k: &ObjectKey| facts.objects.binary_search(k).is_ok();
    let has = |k: &ObjectKey| -> Result<bool, RdyError> { Ok(in_union(k) || held.holds(k)?) };
    for key in facts.objects.iter().filter(|k| k.kind == kinds::SIGNATURE) {
        if held.holds(key)? {
            continue;
        }
        let Some(g) = typed::<Signature>(source, *key)? else {
            continue;
        };
        let landing = ObjectKey {
            kind: kinds::LANDING,
            hash: g.subject,
        };
        let tag = ObjectKey {
            kind: kinds::TAG,
            hash: g.subject,
        };
        let subject = match () {
            _ if has(&landing)? => match typed::<LandingRecord>(source, landing)? {
                Some(record) => SignatureSubject::Landing {
                    hash: g.subject,
                    record,
                },
                None => SignatureSubject::Missing { hash: g.subject },
            },
            _ if has(&tag)? => match typed::<rdy_model::Tag>(source, tag)? {
                Some(record) => SignatureSubject::Tag {
                    hash: g.subject,
                    record,
                    answer: relay_answer(held, source, facts, &g.subject)?,
                },
                None => SignatureSubject::Missing { hash: g.subject },
            },
            _ => SignatureSubject::Missing { hash: g.subject },
        };
        let context = CheckContext {
            subject,
            current_repo: facts.repo_id,
            source_repos: vec![],
            holder: true,
        };
        let check = check_signature(&g, &context, None);
        if check.statement == STATEMENT_MATCH || check.statement == STATEMENT_FOREIGN_REPO {
            continue;
        }
        let hash = key.hash.to_string();
        let e = if check.code.as_deref() == Some(crate::E_SIG_INVALID) {
            crate::sig_invalid(&hash)
        } else {
            crate::sig_object_mismatch(&hash)
        };
        return Err(at_object(e, *key));
    }
    Ok(())
}

/// The relay answer of TAG object `tag` once the take is sealed: the one the upload names for
/// it, else the one the receiver's `answer/tag-object:<tag>` names, if any.
fn relay_answer(
    held: &dyn Held,
    source: &mut dyn ObjectSource,
    facts: &Checks<'_>,
    tag: &Hash,
) -> Result<Option<(Hash, Answer)>, RdyError> {
    let hash = match facts.relay_answers.get(tag) {
        Some(h) => *h,
        None => match held.tag_answer(tag)? {
            Some(v) => match <[u8; 32]>::try_from(v.as_slice()) {
                Ok(b) => Hash(b),
                // a ref that is no hash is the holder fsck's to report: it names no answer
                Err(_) => return Ok(None),
            },
            None => return Ok(None),
        },
    };
    let key = ObjectKey {
        kind: kinds::ANSWER,
        hash,
    };
    Ok(typed::<Answer>(source, key)?.map(|a| (hash, a)))
}

/// The local limits of every block and blob manifest of the upload that the receiver does not
/// hold, as the batch check keeps them for each record (`stream_check::check_batch`): a block's
/// own text, reference, depth and graph limits; a manifest's canonical encoding, its claimed
/// length (the publication blob limit), its chunk count and its chunks' lengths. A removed
/// record has no bytes to judge.
fn check_records(
    held: &dyn Held,
    source: &mut dyn ObjectSource,
    facts: &Checks<'_>,
) -> Result<(), RdyError> {
    let wanted = |k: &&ObjectKey| matches!(k.kind, kinds::BLOCK | kinds::BLOB_MANIFEST);
    for key in facts.objects.iter().filter(wanted) {
        if held.holds(key)? {
            continue;
        }
        let Some(r @ StreamRecord::Present { .. }) = source.record(*key).map_err(to_rdy)? else {
            continue;
        };
        let at = |e: RdyError| at_object(e, *key);
        if key.kind == kinds::BLOCK {
            let b: Block = decode(&r, *key)?;
            publication::check_block_limits(&b).map_err(at)?;
            continue;
        }
        let m: BlobManifest = decode(&r, *key)?;
        let malformed = || {
            to_rdy(
                StreamError::bad_record(0, 0, Reason::RecordDoesNotDecode).with_object(Some(*key)),
            )
        };
        let body = r
            .body()
            .expect("a present record")
            .map_err(|_| malformed())?;
        if !m.is_encoding_of(body) {
            return Err(malformed());
        }
        let l = publication::limits();
        if m.len > l.blob {
            return Err(at(publication::limit("blob", l.blob, "bytes")));
        }
        if !m.chunks_fit() {
            return Err(malformed());
        }
        check_chunk_lengths(source, key.hash, &m)?;
    }
    Ok(())
}

/// The chunk lengths of blob `blob` (manifest `m`), as a blob read keeps them
/// (`rdy_store::check_chunk_len`): each chunk is the bytes still due, at most one chunk's
/// worth, read through the source. A blob with a removed chunk is unavailable to reads, as a
/// removal leaves it, and has no lengths to judge.
fn check_chunk_lengths(
    source: &mut dyn ObjectSource,
    blob: Hash,
    m: &BlobManifest,
) -> Result<(), RdyError> {
    let mut lens = Vec::with_capacity(m.chunks.len());
    for c in &m.chunks {
        let key = ObjectKey {
            kind: kinds::BLOB_CHUNK,
            hash: *c,
        };
        match source.record(key).map_err(to_rdy)? {
            Some(StreamRecord::Present { payload, .. }) => lens.push(payload.len() as u64),
            Some(StreamRecord::Dropped { .. }) => return Ok(()),
            None => return Err(to_rdy(StreamError::unresolved(0, 0, key))),
        }
    }
    let mut left = m.len;
    for len in lens {
        left = rdy_store::check_chunk_len(&blob, left, len).map_err(|e| {
            structural(
                e,
                ObjectKey {
                    kind: kinds::BLOB_MANIFEST,
                    hash: blob,
                },
            )
        })?;
    }
    Ok(())
}

/// The landing rules of every landing of the upload that the receiver does not hold, and the
/// chain rules of the root tag's chain over the source. A landing's fields are judged whether or
/// not its snapshot is shared with another; a held landing was judged when it was taken, so its
/// changes' dependencies are not read again.
fn check_landing_rules(
    held: &dyn Held,
    source: &mut dyn ObjectSource,
    facts: &Checks<'_>,
) -> Result<(), RdyError> {
    let in_union = |k: &ObjectKey| facts.objects.binary_search(k).is_ok();
    for key in facts.objects.iter().filter(|k| k.kind == kinds::LANDING) {
        if held.holds(key)? {
            continue;
        }
        let Some(landing) = typed::<LandingRecord>(source, *key)? else {
            continue;
        };
        // D-CQMA4: local card evidence reads the landed proposal's view, from the upload or the
        // receiver; a proposal neither holds gives none (the typed checks report it)
        let view = if rdy_store::landing_reads_proposal_view(&landing) {
            let pk = ObjectKey {
                kind: kinds::PROPOSAL,
                hash: landing.proposal,
            };
            match in_union(&pk) {
                true => typed::<Proposal>(source, pk)?.map(|p| p.view),
                false => held.proposal_view(&landing.proposal)?,
            }
        } else {
            None
        };
        rdy_store::landing_field_rules(
            &key.hash,
            &landing,
            view.as_deref(),
            &mut |kind, h: &Hash| {
                let k = ObjectKey { kind, hash: *h };
                Ok::<_, Rule>(in_union(&k) || held.holds(&k)?)
            },
        )
        .map_err(|e| e.into_rdy(*key))?;
    }
    let Some(head_hash) = facts.head else {
        return Ok(());
    };
    let head = ObjectKey {
        kind: kinds::LANDING,
        hash: head_hash,
    };
    let chain = check_holder::tag_chain_with(&head_hash, &mut |h| {
        let key = ObjectKey {
            kind: kinds::LANDING,
            hash: *h,
        };
        match typed::<LandingRecord>(source, key) {
            Ok(Some(l)) => Ok(Arc::new(l)),
            Ok(None) => Err(Rule::Other(to_rdy(StreamError::unresolved(0, 0, key)))),
            Err(e) => Err(Rule::Other(e)),
        }
    })
    .map_err(|e| e.into_rdy(head))?;
    check_holder::chain_rules(&facts.refname, &chain, &mut |l, c| {
        let landing = ObjectKey {
            kind: kinds::LANDING,
            hash: *l,
        };
        if held.holds(&landing)? {
            return Ok(None);
        }
        let key = ObjectKey {
            kind: kinds::CHANGE,
            hash: *c,
        };
        // a removed change has no dependencies to read; its approval's checks cover it
        typed::<Change>(source, key)
            .map(|c| c.map(Arc::new))
            .map_err(Rule::Other)
    })
    .map_err(|e| e.into_rdy(head))
}

/// A structural check's failure: a rule the record breaks (the store's `Decode` text), or any
/// other error, which passes through.
enum Rule {
    Broken(StoreError),
    Other(RdyError),
}

impl From<StoreError> for Rule {
    fn from(e: StoreError) -> Rule {
        match e {
            StoreError::Decode(_) => Rule::Broken(e),
            // a bound of the walk (`holder check exceeds ...`) is the holder's E_LIMIT
            StoreError::Refused(_) => Rule::Other(crate::holder::holder_error(e)),
            e => Rule::Other(e.into()),
        }
    }
}

impl Rule {
    /// The engine error of this failure, a broken rule naming the object `key`.
    fn into_rdy(self, key: ObjectKey) -> RdyError {
        match self {
            Rule::Broken(e) => structural(e, key),
            Rule::Other(e) => e,
        }
    }
}

/// E_BAD_RECORD for the object `key`, which breaks the structural rule `e` names: the holder
/// fsck's own text, refused before anything is taken or selected.
fn structural(e: StoreError, key: ObjectKey) -> RdyError {
    let message = match e {
        StoreError::Decode(m) => m,
        e => e.to_string(),
    };
    to_rdy(StreamError {
        code: "E_BAD_RECORD",
        message,
        fix: STRUCTURE_FIX.into(),
        record: None,
        offset: 0,
        object: Some(key),
    })
}

/// The fix of a structural refusal.
const STRUCTURE_FIX: &str = "upload the history as its source project exported it";

/// `e`, an engine limit error of the record `key`, with the one issue the stream conversion
/// gives: the same code, message and fix, naming the object.
fn at_object(e: RdyError, key: ObjectKey) -> RdyError {
    to_rdy(StreamError {
        code: e.code,
        message: e.message,
        fix: e.fix,
        record: None,
        offset: 0,
        object: Some(key),
    })
}

thread_local! {
    static LANDING_CHARGES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static LANDING_RECHECKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(feature = "test-support")]
thread_local! {
    static BASE_LANDING_CHECK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Counts `n` blocks charged to a landing snapshot's limits.
fn count_landing_charges(n: u64) {
    LANDING_CHARGES.with(|c| c.set(c.get().wrapping_add(n)));
}

/// Tests only: how many blocks this thread has charged to a landing snapshot's limits (each
/// block of each snapshot the base check reads, each new block of a landing the delta check
/// reads).
#[doc(hidden)]
pub fn landing_charges_for_tests() -> u64 {
    LANDING_CHARGES.with(std::cell::Cell::get)
}

/// Tests only: how many landings the delta check on this thread refused and handed to the base
/// check, which gives the refusal its first error.
#[doc(hidden)]
pub fn landing_rechecks_for_tests() -> u64 {
    LANDING_RECHECKS.with(std::cell::Cell::get)
}

/// Tests only (the `test-support` feature): checks every landing on this thread by the base
/// check, its whole snapshot, until the guard drops: the oracle of the delta check.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn base_landing_check_for_tests() -> BaseLandingCheck {
    BaseLandingCheck(BASE_LANDING_CHECK.with(|c| c.replace(true)))
}

/// Restores the landing check [`base_landing_check_for_tests`] replaced when dropped.
#[cfg(feature = "test-support")]
#[doc(hidden)]
#[must_use = "the base check runs only while the guard lives"]
pub struct BaseLandingCheck(bool);

#[cfg(feature = "test-support")]
impl Drop for BaseLandingCheck {
    fn drop(&mut self) {
        BASE_LANDING_CHECK.with(|c| c.set(self.0));
    }
}

/// Whether a test asked this thread for the base check ([`base_landing_check_for_tests`]).
fn base_landing_check() -> bool {
    #[cfg(feature = "test-support")]
    if BASE_LANDING_CHECK.with(std::cell::Cell::get) {
        return true;
    }
    false
}

/// Checks the snapshot of every landing of the upload that the receiver does not hold, by the
/// chain checks every boundary shares (`rdy_store::snapshot::check_snapshot_chains`): under the
/// upload's `snapshot_delta` feature, the six rules of each new landing's delta, walked oldest
/// first with one running map, so each delta is applied once and no landing's map is folded
/// from an empty start; without it, each held SNAPSHOT stored canonically. A version a delta
/// sets is read once, for rule 6 and for the snapshot's blocks. A snapshot several landings
/// share has its blocks checked once. The blocks of the last snapshot that the next one names
/// are kept for it, so a history whose landings share most blocks reads each shared version
/// about once; nothing older is kept.
///
/// Without `snapshot_delta`, every block is charged to the snapshot's resource budget
/// (`SnapshotBudget`: selection, text, references, graph) before it is kept, the kept ones from
/// the last snapshot first, and the whole snapshot then keeps [`check_snapshot_limits`]
/// ([`map_blocks`]). Under it, each landing is charged by its delta ([`DeltaCheck`]): its counted
/// limits start from the snapshot checked before it and move by the blocks that differ, and its
/// relational rules run in full only when its structure changed. A landing the delta check
/// refuses is checked again by [`map_blocks`], so every refusal is the base check's, with its
/// first error. Either way the blocks held at any time are within the Publications limits of one
/// snapshot, plus the one block being read: a snapshot past the limits is refused before it is
/// materialized, and the memory a check holds follows the limits, not the upload.
///
/// With `keep`, a landing the receiver does not hold, a copy of that landing's snapshot and
/// blocks is kept as this check built them and returned, keyed by the snapshot's hash
/// ([`CheckedSnapshot`]); it is within the Publications limits of one snapshot too.
fn check_landings(
    held: &dyn Held,
    source: &mut dyn ObjectSource,
    facts: &Checks<'_>,
    keep: Option<Hash>,
) -> Result<Option<CheckedSnapshot>, RdyError> {
    let keep_state = match keep {
        Some(hash) => {
            let key = ObjectKey {
                kind: kinds::LANDING,
                hash,
            };
            if held.holds(&key)? {
                None
            } else {
                typed::<LandingRecord>(source, key)?.map(|l| l.state)
            }
        }
        None => None,
    };
    // the new landings: the receiver holds the others, and they were checked when taken
    let mut new: Vec<(Hash, LandingRecord)> = Vec::new();
    for key in facts.objects.iter().filter(|k| k.kind == kinds::LANDING) {
        if held.holds(key)? {
            continue;
        }
        if let Some(landing) = typed::<LandingRecord>(source, *key)? {
            new.push((key.hash, landing));
        }
    }
    let landings: Vec<(Hash, &LandingRecord)> = new.iter().map(|(h, l)| (*h, l)).collect();
    let deltas = facts
        .features
        .has(rdy_store::format::FEATURE_SNAPSHOT_DELTA);
    let mut kept = None;
    let mut checked: HashSet<Hash> = HashSet::new();
    let mut last: BTreeMap<Hash, Block> = BTreeMap::new();
    // the versions rule 6 read for the landing being checked, kept for its blocks; each one is
    // charged to a snapshot budget before it is kept, so what is kept stays within the limits
    // of one snapshot (the landing's map holds every version its delta sets; a delta that sets
    // more than one snapshot may hold is refused here, with the error the map would have)
    let fresh: RefCell<BTreeMap<Hash, Block>> = RefCell::new(BTreeMap::new());
    let fresh_budget: RefCell<SnapshotBudget> = RefCell::new(SnapshotBudget::new());
    // under deltas the landings are walked oldest first along their chains, so each one is
    // charged by what differs from the snapshot checked before it; in hash order, each whole
    let mut delta = (deltas && !base_landing_check()).then(DeltaCheck::default);
    let mut snapshots = RecordSnapshots::new(source);
    check_snapshot_chains(
        &mut snapshots,
        deltas,
        &landings,
        &mut |s: &mut RecordSnapshots<'_, '_>, version: &Hash| {
            let block = read_block(s.source(), *version).map_err(ChainError::Rdy)?;
            let id = block.as_ref().map(|b| b.id.clone());
            if let Some(b) = block {
                fresh_budget
                    .borrow_mut()
                    .charge(&b)
                    .map_err(ChainError::Rdy)?;
                fresh.borrow_mut().insert(*version, b);
            }
            Ok(id)
        },
        &mut |s, _, landing, map| {
            *fresh_budget.borrow_mut() = SnapshotBudget::new();
            let mut fresh = std::mem::take(&mut *fresh.borrow_mut());
            if !checked.insert(landing.state) {
                return Ok(());
            }
            let blocks = match delta.as_mut() {
                Some(d) => d.blocks(s.source(), &landing.state, map, &mut last, &mut fresh),
                None => map_blocks(s.source(), &landing.state, map, &mut last, &mut fresh),
            }
            .map_err(ChainError::Rdy)?;
            if keep_state == Some(landing.state) {
                kept = Some(CheckedSnapshot {
                    state: landing.state,
                    snapshot: StateSnapshot {
                        blocks: map.clone(),
                    },
                    blocks: blocks.clone(),
                });
            }
            last = blocks;
            Ok(())
        },
    )
    .map_err(|e| match e {
        ChainError::Stream(e) => to_rdy(e),
        ChainError::Rdy(e) => e,
    })?;
    Ok(kept)
}

/// A refusal of [`check_landings`]: a chain rule's (a stream error) or a block check's.
enum ChainError {
    Stream(StreamError),
    Rdy(RdyError),
}

impl From<StreamError> for ChainError {
    fn from(e: StreamError) -> Self {
        ChainError::Stream(e)
    }
}

/// The tag of a map cache that one check owns for one source: nothing else shares it.
const LOCAL_MAPS: CacheTag = CacheTag {
    source: 0,
    epoch: 0,
};

/// One snapshot as [`check_landings`] built it through a take's checked source: its hash, its
/// record and its blocks by version, each charged to the snapshot's budget and the whole kept
/// within [`check_snapshot_limits`]. A publication take hands the root landing's to
/// [`materialize_landing`] instead of reading that snapshot again (D-91DZW: the facts are
/// resolved inside the take, before the append, from the same checked source; TASK-2324).
pub(crate) struct CheckedSnapshot {
    state: Hash,
    snapshot: StateSnapshot,
    blocks: BTreeMap<Hash, Block>,
}

/// The blocks of landing `landing`'s snapshot (its record is `record`), by version, read through
/// `source` within the Publications
/// limits of one snapshot (see [`check_landings`]): each entry must name a version of its own
/// block, a removed version reads as its approved residue's stub (and as nothing when no residue
/// describes it), every block is charged to the snapshot's budget before it is kept, and the
/// whole snapshot then keeps [`check_snapshot_limits`]. The blocks of `last` that the snapshot
/// names are reused, charged first; `last` is left empty. Returns the snapshot record too.
///
/// The map is the source's one map read (`rdy_store::snapshot`): a held SNAPSHOT, or the fold
/// of the landing's deltas, through `maps` when given.
fn snapshot_blocks(
    source: &mut dyn ObjectSource,
    maps: Option<&MapCache>,
    landing: Hash,
    record: &LandingRecord,
    last: &mut BTreeMap<Hash, Block>,
) -> Result<(StateSnapshot, BTreeMap<Hash, Block>), RdyError> {
    let state = record.state;
    let snapshot = read_landing_snapshot(
        &mut RecordSnapshots::new(source),
        maps.map(|m| (m, LOCAL_MAPS)),
        &landing,
        record,
    )
    .map_err(to_rdy)?;
    let blocks = map_blocks(source, &state, &snapshot.blocks, last, &mut BTreeMap::new())?;
    Ok((snapshot, blocks))
}

/// The blocks of map `map` (snapshot `state`'s), by version, as [`snapshot_blocks`] reads them:
/// the blocks of `last` it names first (charged first), then the versions of `fresh` (read
/// already, for rule 6), then each other version read through `source`. Each entry must name a
/// version of its own block; a removed version no residue describes reads as nothing. `last`
/// and `fresh` are left empty.
fn map_blocks(
    source: &mut dyn ObjectSource,
    state: &Hash,
    map: &BTreeMap<BlockId, Hash>,
    last: &mut BTreeMap<Hash, Block>,
    fresh: &mut BTreeMap<Hash, Block>,
) -> Result<BTreeMap<Hash, Block>, RdyError> {
    // the kept blocks are this snapshot's only, charged before any other is read
    let named: HashSet<&Hash> = map.values().collect();
    last.retain(|v, _| named.contains(v));
    drop(named);
    let mut budget = SnapshotBudget::new();
    for b in last.values() {
        count_landing_charges(1);
        budget.charge(b)?;
    }
    let mut blocks: BTreeMap<Hash, Block> = BTreeMap::new();
    for (id, version) in map {
        let (block, charged) = match last.remove(version) {
            Some(b) => (b, true),
            None => match fresh.remove(version) {
                Some(b) => (b, false),
                None => match read_block(source, *version)? {
                    Some(b) => (b, false),
                    // a removed version no residue describes reads as nothing
                    None => continue,
                },
            },
        };
        if block.id != *id {
            return Err(foreign_version(state, id, version, &block.id));
        }
        if !charged {
            count_landing_charges(1);
            budget.charge(&block)?;
        }
        blocks.insert(*version, block);
    }
    last.clear();
    fresh.clear();
    check_snapshot_limits(blocks.values(), |h| manifest(source, *h))?;
    Ok(blocks)
}

/// Where [`DeltaCheck::blocks`] took a block from, to give it back for the base check.
#[derive(Clone, Copy)]
enum Taken {
    Last,
    Fresh,
    Read,
}

/// The delta check of [`check_landings`] under `snapshot_delta`: the counted limits of the
/// snapshot checked last ([`SnapshotTally`]) and the charge of each of its blocks, by version.
/// Its versions are those of `last`, the blocks [`check_landings`] keeps from that snapshot.
/// Nothing is held before the first snapshot, or after a landing the delta check refused.
#[derive(Default)]
struct DeltaCheck {
    held: Option<(HashMap<Hash, BlockCharge>, SnapshotTally)>,
}

impl DeltaCheck {
    /// [`map_blocks`] of map `map` (snapshot `state`'s), with the same reads in the same order
    /// and the same result, charged by its delta: the blocks of `last` it does not name are
    /// uncharged first, the blocks of `last` it names are kept with their charges, and each other
    /// block is charged ([`BlockCharge::of`]) as it is read, before it is kept. The counts only
    /// grow while the blocks are read, so the first block that puts the snapshot over a counted
    /// limit refuses it, and the blocks held stay within the limits of one snapshot, as
    /// [`map_blocks`] keeps them. The relational steps ([`check_snapshot_shape`]) then run only
    /// when the blocks that differ change the snapshot's structure
    /// ([`BlockCharge::same_shape`]), and its reference rows ([`check_snapshot_rows`]) only for
    /// blocks with an occurrence over a row bound. With nothing held, every block is charged and
    /// every step runs.
    ///
    /// When a read, a block or a limit fails, every block taken is given back and [`map_blocks`]
    /// checks the snapshot again, so a refusal and its first error are the base check's.
    fn blocks(
        &mut self,
        source: &mut dyn ObjectSource,
        state: &Hash,
        map: &BTreeMap<BlockId, Hash>,
        last: &mut BTreeMap<Hash, Block>,
        fresh: &mut BTreeMap<Hash, Block>,
    ) -> Result<BTreeMap<Hash, Block>, RdyError> {
        let named: HashSet<&Hash> = map.values().collect();
        let mut dropped: Vec<Hash> = Vec::new();
        last.retain(|v, _| {
            let keep = named.contains(v);
            if !keep {
                dropped.push(*v);
            }
            keep
        });
        drop(named);
        let mut blocks: BTreeMap<Hash, Block> = BTreeMap::new();
        let mut taken: Vec<(Hash, Taken)> = Vec::new();
        if self.charge(source, map, last, fresh, &dropped, &mut blocks, &mut taken) {
            return Ok(blocks);
        }
        // the base check of this snapshot, from what the base check would hold
        self.held = None;
        LANDING_RECHECKS.with(|c| c.set(c.get().wrapping_add(1)));
        for (version, from) in taken {
            let Some(b) = blocks.remove(&version) else {
                continue;
            };
            match from {
                Taken::Last => {
                    last.insert(version, b);
                }
                Taken::Fresh => {
                    fresh.insert(version, b);
                }
                Taken::Read => {}
            }
        }
        map_blocks(source, state, map, last, fresh)
    }

    /// The reads and checks of [`DeltaCheck::blocks`]: each block of `map` taken into `blocks`
    /// (noted in `taken`), the held tally moved from the snapshot checked last (`dropped` the
    /// versions of `last` that `map` does not name) to this one. Whether the snapshot keeps every
    /// limit; nothing is held after a refusal.
    #[allow(
        clippy::too_many_arguments,
        reason = "the reads of map_blocks, and what they took for a recheck"
    )]
    fn charge(
        &mut self,
        source: &mut dyn ObjectSource,
        map: &BTreeMap<BlockId, Hash>,
        last: &mut BTreeMap<Hash, Block>,
        fresh: &mut BTreeMap<Hash, Block>,
        dropped: &[Hash],
        blocks: &mut BTreeMap<Hash, Block>,
        taken: &mut Vec<(Hash, Taken)>,
    ) -> bool {
        let (mut charges, mut tally, whole) = match self.held.take() {
            Some((charges, tally)) => (charges, tally, false),
            None => (HashMap::new(), SnapshotTally::default(), true),
        };
        // the blocks the snapshot no longer holds first: the counts then only grow
        let mut removed: Vec<BlockCharge> = Vec::new();
        if !whole {
            for v in dropped {
                if let Some(c) = charges.remove(v) {
                    tally.remove(&c);
                    removed.push(c);
                }
            }
        }
        let mut added: Vec<Hash> = Vec::new();
        for (id, version) in map {
            let (block, from) = match last.remove(version) {
                Some(b) => (b, Taken::Last),
                None => match fresh.remove(version) {
                    Some(b) => (b, Taken::Fresh),
                    None => match read_block(source, *version) {
                        Ok(Some(b)) => (b, Taken::Read),
                        // a removed version no residue describes reads as nothing
                        Ok(None) => continue,
                        Err(_) => return false,
                    },
                },
            };
            // a kept block is charged already; one with no charge held is charged as new
            let new = !matches!(from, Taken::Last) || !charges.contains_key(version);
            let foreign = block.id != *id;
            let charge = match new && !foreign {
                true => {
                    count_landing_charges(1);
                    BlockCharge::of(&block, *version).ok()
                }
                false => None,
            };
            blocks.insert(*version, block);
            taken.push((*version, from));
            if foreign {
                return false;
            }
            if let Some(c) = charge {
                if tally.add(&c, &mut |h| manifest(source, *h)).is_err() || !tally.within() {
                    return false;
                }
                charges.insert(*version, c);
                added.push(*version);
            } else if new {
                return false;
            }
        }
        let shaped = !whole && {
            let removed: Vec<&BlockCharge> = removed.iter().collect();
            let added: Vec<&BlockCharge> = added.iter().map(|v| &charges[v]).collect();
            BlockCharge::same_shape(&removed, &added)
        };
        if !shaped && check_snapshot_shape(blocks.values()).is_err() {
            return false;
        }
        if tally.has_long_rows() {
            let long = blocks
                .iter()
                .filter(|(v, _)| charges.get(*v).is_some_and(BlockCharge::long_rows))
                .map(|(_, b)| b);
            if check_snapshot_rows(blocks.values(), long).is_err() {
                return false;
            }
        }
        self.held = Some((charges, tally));
        true
    }
}

/// The state of landing `landing`, read through `source` (a take's upload over its holder, with
/// approved removals as their drops) and materialized within the Publications limits of one
/// snapshot: the bounded read [`check_landings`] makes of each new landing, with the same
/// errors. A removed block reads as its approved residue's stub, with its original version
/// hash; one no residue describes reads as nothing.
///
/// `checked` is the snapshot the same take's [`check_landings`] built through the same
/// `source`: when it is the landing's snapshot (the same snapshot hash), its blocks are used and
/// the snapshot is not read again, with the same result. Otherwise (none was kept: the landing
/// is held already) the snapshot is read here.
pub(crate) fn materialize_landing(
    source: &mut dyn ObjectSource,
    landing: Hash,
    checked: Option<CheckedSnapshot>,
) -> Result<Materialized, RdyError> {
    let key = ObjectKey {
        kind: kinds::LANDING,
        hash: landing,
    };
    let record = typed::<LandingRecord>(source, key)?
        .ok_or_else(|| to_rdy(StreamError::unresolved(0, 0, key)))?;
    let (snapshot, blocks) = match checked {
        Some(c) if c.state == record.state => {
            crate::publication_take::count_root_snapshot_reuse();
            (c.snapshot, c.blocks)
        }
        _ => snapshot_blocks(source, None, landing, &record, &mut BTreeMap::new())?,
    };
    let by_id = blocks.into_values().map(|b| (b.id.clone(), b)).collect();
    Ok(Materialized::build(snapshot, by_id))
}

/// [`materialize_landing`] with no checked root (a test hook): the state of landing `landing`
/// read through `source`, its map by the source's one map read.
#[doc(hidden)]
pub fn materialize_landing_for_tests(
    source: &mut dyn ObjectSource,
    landing: Hash,
) -> Result<Materialized, RdyError> {
    materialize_landing(source, landing, None)
}

// ---------------------------------------------------------------------------------------------
// the publication reads of a take's checked source

/// The settings a publication take resolves its profile with: the holder's pack and the title
/// and description its published state captured.
pub(crate) struct SourceSettings<'a> {
    pub(crate) pack: &'a Pack,
    pub(crate) title: &'a str,
    pub(crate) description: Option<&'a str>,
}

/// A [`PublicationSource`] over a take's checked source (the upload over the holder, approved
/// removals as their drops), borrowed for one resolution, with the holder's captured settings.
/// Nothing of the upload is collected: each read goes to the source, through a `RefCell` that
/// lends its cursor to the trait's shared reads. A blob is masked as the holder will mask it once
/// the take is sealed: by a removal that names its manifest or drops one of its chunks (the
/// holder's own, then one of the upload's applies). The masks come from the holder's index and
/// the upload's request records: no chunk payload is read to report facts.
pub(crate) struct ObjectPublicationSource<'a, 's> {
    source: RefCell<&'a mut (dyn ObjectSource + 's)>,
    held: &'a dyn Held,
    facts: &'a UploadFacts,
    settings: SourceSettings<'a>,
    /// The manifests the upload's own applies name and the chunks their spans drop, to their
    /// requests; read once, when a blob is first asked about.
    marks: RefCell<Option<BTreeMap<ObjectKey, Hash>>>,
}

impl<'a, 's> ObjectPublicationSource<'a, 's> {
    pub(crate) fn new(
        source: &'a mut (dyn ObjectSource + 's),
        held: &'a dyn Held,
        facts: &'a UploadFacts,
        settings: SourceSettings<'a>,
    ) -> ObjectPublicationSource<'a, 's> {
        ObjectPublicationSource {
            source: RefCell::new(source),
            held,
            facts,
            settings,
            marks: RefCell::new(None),
        }
    }

    /// The present record `key`, decoded within its bounds; None when the source does not hold
    /// it intact.
    fn typed<T: serde::de::DeserializeOwned + 'static>(
        &self,
        key: ObjectKey,
    ) -> Result<Option<T>, RdyError> {
        match self.record(key)? {
            Some(r @ StreamRecord::Present { .. }) => decode(&r, key).map(Some),
            _ => Ok(None),
        }
    }

    /// The record `key` as the source gives it: every read of this source goes through here, so
    /// a chunk payload it returns is counted (a take reads none to report its facts).
    fn record(&self, key: ObjectKey) -> Result<Option<StreamRecord>, RdyError> {
        let record = self.source.borrow_mut().record(key).map_err(to_rdy)?;
        if key.kind == kinds::BLOB_CHUNK && matches!(record, Some(StreamRecord::Present { .. })) {
            crate::publication_take::count_blob_payload_read();
        }
        Ok(record)
    }

    /// The request of the approved apply `apply`.
    fn request_of(&self, apply: Hash) -> Result<Hash, RdyError> {
        let key = ObjectKey {
            kind: kinds::REDACTION_APPLY,
            hash: apply,
        };
        self.typed::<RedactionApply>(key)?
            .map(|a| a.request)
            .ok_or_else(|| to_rdy(StreamError::unresolved(0, 0, key)))
    }

    /// The request that removes or names object `key` once the take is sealed: the holder's,
    /// else the first of the upload's new applies (in key order, as the take masks) whose
    /// request names it. Reads the holder's index and the upload's request records only, never a
    /// chunk payload.
    fn mark(&self, key: ObjectKey) -> Result<Option<Hash>, RdyError> {
        if let Some(request) = self.held.redaction_of(&key)? {
            return Ok(Some(request));
        }
        if self.marks.borrow().is_none() {
            let mut marks = BTreeMap::new();
            let applies = self
                .facts
                .objects
                .iter()
                .filter(|k| k.kind == kinds::REDACTION_APPLY);
            for apply in applies {
                if self.held.holds(apply)? {
                    continue;
                }
                let request = self.request_of(apply.hash)?;
                let request_key = ObjectKey {
                    kind: kinds::REDACTION,
                    hash: request,
                };
                let Some(r) = self.typed::<rdy_model::redaction::Redaction>(request_key)? else {
                    continue;
                };
                // the manifests it names, and the chunks its spans drop (the objects
                // `sync_proof::check` authorizes)
                let manifests = r.manifest.blobs.iter().map(|b| ObjectKey {
                    kind: kinds::BLOB_MANIFEST,
                    hash: *b,
                });
                let chunks = r
                    .manifest
                    .spans
                    .iter()
                    .filter(|s| s.kind == kinds::BLOB_CHUNK)
                    .map(|s| ObjectKey {
                        kind: kinds::BLOB_CHUNK,
                        hash: s.hash,
                    });
                for k in manifests.chain(chunks) {
                    marks.entry(k).or_insert(request);
                }
            }
            *self.marks.borrow_mut() = Some(marks);
        }
        Ok(self
            .marks
            .borrow()
            .as_ref()
            .and_then(|m| m.get(&key).copied()))
    }

    /// The one removal walk of blob `h`: the manifest's mark, then each chunk's. `step` answers
    /// each request and may break the walk. A blob the source lacks has none. A chunk's mark is
    /// the request that drops it ([`Self::mark`]): every dropped chunk of the take fits an
    /// approval, so no chunk record is read.
    fn walk(
        &self,
        h: &Hash,
        step: &mut dyn FnMut(Hash) -> Result<ControlFlow<()>, RdyError>,
    ) -> Result<(), RdyError> {
        let Some(manifest) = PublicationSource::manifest(self, h)? else {
            return Ok(());
        };
        let manifest_key = ObjectKey {
            kind: kinds::BLOB_MANIFEST,
            hash: *h,
        };
        if let Some(request) = self.mark(manifest_key)?
            && step(request)?.is_break()
        {
            return Ok(());
        }
        for c in &manifest.chunks {
            let key = ObjectKey {
                kind: kinds::BLOB_CHUNK,
                hash: *c,
            };
            if let Some(request) = self.mark(key)?
                && step(request)?.is_break()
            {
                break;
            }
        }
        Ok(())
    }
}

impl PublicationSource for ObjectPublicationSource<'_, '_> {
    fn pack(&self) -> &Pack {
        self.settings.pack
    }

    fn title(&self) -> &str {
        self.settings.title
    }

    fn description(&self) -> Option<&str> {
        self.settings.description
    }

    fn manifest(&self, blob: &Hash) -> Result<Option<BlobManifest>, RdyError> {
        self.typed(ObjectKey {
            kind: kinds::BLOB_MANIFEST,
            hash: *blob,
        })
    }

    fn blob_available(&self, blob: &Hash) -> Result<bool, RdyError> {
        if PublicationSource::manifest(self, blob)?.is_none() {
            return Ok(false);
        }
        Ok(self.removed_blob(blob)?.is_none())
    }

    fn blob(&self, blob: &Hash) -> Result<Vec<u8>, RdyError> {
        if let Some(request) = self.removed_blob(blob)? {
            return Err(StoreError::Redacted { request }.into());
        }
        let m = PublicationSource::manifest(self, blob)?.ok_or(StoreError::NotFound(*blob))?;
        let l = publication::limits();
        if m.len > l.blob {
            return Err(publication::limit("blob", l.blob, "bytes"));
        }
        let mut out = Vec::new();
        out.try_reserve_exact(m.len as usize)
            .map_err(|_| to_rdy(StreamError::allocation(None, 0)))?;
        let mut left = m.len;
        for c in &m.chunks {
            let key = ObjectKey {
                kind: kinds::BLOB_CHUNK,
                hash: *c,
            };
            let bytes = match self.record(key)? {
                Some(StreamRecord::Present { payload, .. }) => payload,
                _ => return Err(StoreError::NotFound(*c).into()),
            };
            left = rdy_store::check_chunk_len(blob, left, bytes.len() as u64)?;
            out.extend_from_slice(&bytes);
        }
        Ok(out)
    }

    fn removed_blob(&self, blob: &Hash) -> Result<Option<Hash>, RdyError> {
        let mut first = None;
        self.walk(blob, &mut |request| {
            first = Some(request);
            Ok(ControlFlow::Break(()))
        })?;
        Ok(first)
    }

    fn visit_blob_redactions(
        &self,
        blob: &Hash,
        visit: &mut dyn FnMut(Hash) -> Result<(), RdyError>,
    ) -> Result<(), RdyError> {
        self.walk(blob, &mut |request| {
            visit(request)?;
            Ok(ControlFlow::Continue(()))
        })
    }
}

/// E_BAD_RECORD: snapshot `s` names `version`, a version of another block, for block `id` (the
/// holder's fsck rule, refused before it is taken).
fn foreign_version(s: &Hash, id: &BlockId, version: &Hash, other: &BlockId) -> RdyError {
    structural(
        StoreError::Decode(format!(
            "snapshot {s}: block {id} names version {version}, which is a version of {other}"
        )),
        ObjectKey {
            kind: kinds::SNAPSHOT,
            hash: *s,
        },
    )
}

/// Block version `version` as a read sees it: its record, or for a removed version the stub its
/// residue gives (None when no residue describes it).
fn read_block(source: &mut dyn ObjectSource, version: Hash) -> Result<Option<Block>, RdyError> {
    let key = ObjectKey {
        kind: kinds::BLOCK,
        hash: version,
    };
    match source.record(key).map_err(to_rdy)? {
        Some(r @ StreamRecord::Present { .. }) => decode(&r, key).map(Some),
        Some(StreamRecord::Dropped {
            apply,
            residue: Some(residue),
            ..
        }) => {
            let apply_key = ObjectKey {
                kind: kinds::REDACTION_APPLY,
                hash: apply,
            };
            let residue_key = ObjectKey {
                kind: kinds::REDACTION_RESIDUE,
                hash: residue,
            };
            let apply = typed::<RedactionApply>(source, apply_key)?
                .ok_or_else(|| to_rdy(StreamError::unresolved(0, 0, apply_key)))?;
            match typed::<RedactionResidue>(source, residue_key)? {
                Some(RedactionResidue::Block(b)) if b.version == version => {
                    Ok(Some(b.stub(apply.request)))
                }
                Some(_) => Err(to_rdy(
                    StreamError::bad_record(0, 0, Reason::InvalidRemovalProof)
                        .with_object(Some(key)),
                )),
                None => Err(to_rdy(StreamError::unresolved(0, 0, residue_key))),
            }
        }
        Some(StreamRecord::Dropped { residue: None, .. }) => Ok(None),
        None => Err(to_rdy(StreamError::unresolved(0, 0, key))),
    }
}

/// Blob manifest `h`, if the source holds it intact.
fn manifest(source: &mut dyn ObjectSource, h: Hash) -> Result<Option<BlobManifest>, RdyError> {
    typed(
        source,
        ObjectKey {
            kind: kinds::BLOB_MANIFEST,
            hash: h,
        },
    )
}

/// The present record `key` of `source`, decoded within its bounds; None when the source does
/// not hold it intact.
fn typed<T: serde::de::DeserializeOwned + 'static>(
    source: &mut dyn ObjectSource,
    key: ObjectKey,
) -> Result<Option<T>, RdyError> {
    // through the record's encoding (`rdy_store::codec`)
    match source
        .record(key)
        .map_err(to_rdy)?
        .as_ref()
        .and_then(StreamRecord::typed)
    {
        Some(r) => r
            .map(Some)
            .map_err(|e| to_rdy(StreamError::from_record(0, 0, &e).with_object(Some(key)))),
        None => Ok(None),
    }
}

/// The present record `r` of `key`, decoded within its bounds through its encoding
/// (`rdy_store::codec`).
fn decode<T: serde::de::DeserializeOwned + 'static>(
    r: &StreamRecord,
    key: ObjectKey,
) -> Result<T, RdyError> {
    r.typed()
        .expect("a present record")
        .map_err(|e| to_rdy(StreamError::from_record(0, 0, &e).with_object(Some(key))))
}
