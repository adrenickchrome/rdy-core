//! Redaction requests, residues and the active mask (plan Redaction; D-600CW: "Every change is
//! an entry in the log, a redaction included"; D-3M81W: a removed version reads as a stub that
//! names its redaction).
//!
//! A request (kind `REDACTION`) is recorded with its residues (kind `REDACTION_RESIDUE`), its
//! zero-op carrier change and the carrier's view commit in one batch, by
//! [`Store::prepare_redaction`] then [`Store::commit_redaction`]. That batch removes nothing.
//! The derived tables map the carrier to its request and each request to the objects and frame
//! payloads it removes, whether or not it is applied. Only an apply record (kind
//! `REDACTION_APPLY`) puts a request's objects and spans into the active mask; the earliest apply
//! in log order keeps an object or a frame.
//!
//! Reads go through the mask: [`StoreReader::get_raw`] and the raw walker refuse a masked payload
//! with [`StoreError::Redacted`], [`StoreReader::get_block`] and [`StoreReader::change`] return
//! projections built from residues, and a blob with a masked manifest or chunk is unavailable.
//! A write never brings a masked hash back, and never serializes a projection.
use crate::error::StoreError;
use crate::index::{IndexEntry, RedactedSpan};
use crate::kinds::{self, BlobManifest};
use crate::segment::{HEADER, Location};
use crate::store::{decode, encode};
use crate::view::Owner;
use crate::{Store, StoreReader};
use rdy_model::redaction::{
    BlockResidue, CARRIER_MESSAGE, ChangeResidue, RedactTarget, Redaction, RedactionApply,
    RedactionResidue, ResidualOp, encode_into, record_buffer,
};
use rdy_model::{Block, BlockId, Change, ChangeLinks, Hash, LandingRecord, Op, RepoId};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// The kinds whose payloads a redaction may remove: block versions, the changes that embed them
/// and blob chunks. Every other kind is metadata or history and stays intact.
pub const REMOVABLE_KINDS: [u8; 3] = [kinds::BLOCK, kinds::CHANGE, kinds::BLOB_CHUNK];

/// Whether a payload of `kind` may be removed (see [`REMOVABLE_KINDS`]).
pub fn is_removable(kind: u8) -> bool {
    REMOVABLE_KINDS.contains(&kind)
}

/// Whether `kind` (a raw or a logical kind) is one of the redaction record kinds, which only the
/// store's checked redaction writers write (the carried record only through a load's ingest, `Ingest::append_carried`).
pub fn is_redaction_kind(kind: u8) -> bool {
    matches!(
        crate::codec::logical_kind(kind),
        kinds::REDACTION
            | kinds::REDACTION_RESIDUE
            | kinds::REDACTION_APPLY
            | kinds::REDACTION_CARRIED
    )
}

/// Refuses a redaction record among `items` offered to a public writer (`write`, `put`, `seal`):
/// only the store's checked redaction writers write one.
pub(crate) fn refuse_redaction_kinds(items: &[(u8, Vec<u8>)]) -> Result<(), StoreError> {
    match items.iter().find(|(k, _)| is_redaction_kind(*k)) {
        Some((kind, _)) => Err(StoreError::Refused(format!(
            "object kind {kind} is a redaction record: only the store's checked redaction writers write one"
        ))),
        None => Ok(()),
    }
}

/// The `limit` texts of [`StoreError::RedactionLimit`]: exactly these, in this order.
pub mod limit {
    pub const TARGETS: &str = "256 targets";
    pub const TARGET_BYTES: &str = "256 bytes per target";
    pub const SELECTED: &str = "100000 selected objects";
    pub const FRAMES: &str = "1000000 scanned frames";
    pub const BYTES: &str = "2147483648 scanned bytes";
    pub const ROWS: &str = "100000 report rows";
    pub const RECORD: &str = "16777216 bytes per record";
    pub const STRING: &str = "1048576 bytes per string";
    pub const LEVELS: &str = "64 field levels";
    pub const SOURCES: &str = "4096 source strings";
    /// The physical spans of one carried record (`crate::redaction_carried`).
    pub const CARRIED_SPANS: &str = "100000 carried spans";
    pub const ALL: [&str; 11] = [
        TARGETS,
        TARGET_BYTES,
        SELECTED,
        FRAMES,
        BYTES,
        ROWS,
        RECORD,
        CARRIED_SPANS,
        STRING,
        LEVELS,
        SOURCES,
    ];
}

/// The most targets a request names (inclusive).
pub const MAX_TARGETS: usize = 256;
/// The most UTF-8 bytes of one target's selector (inclusive).
pub const MAX_TARGET_BYTES: usize = 256;
/// The most selected versions and manifests of one request (inclusive).
pub const MAX_SELECTED: usize = 100_000;
/// The most frames one scan reads (inclusive).
pub const MAX_SCANNED_FRAMES: u64 = 1_000_000;
/// The most frame bytes one scan reads (inclusive).
pub const MAX_SCANNED_BYTES: u64 = 2_147_483_648;

/// One frame of the log as the record walker hands it out. `Present` holds the original payload.
/// `Dropped` is a frame whose payload an applied redaction removed: its header facts, the apply
/// record that authorized it and the residue that replaces it for reads. Not a persisted kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredFrame<'a> {
    Present {
        kind: u8,
        hash: Hash,
        payload: &'a [u8],
    },
    Dropped {
        kind: u8,
        hash: Hash,
        len: u32,
        apply: Hash,
        residue: Option<Hash>,
    },
}

/// A request checked against the store, ready for [`Store::commit_redaction`]. Only
/// [`Store::prepare_redaction`] builds one; preparing wrote nothing.
#[derive(Clone, Debug)]
pub struct PreparedRedaction {
    checked: Checked,
    /// The owner the carrier's commit claims its view for, as an ordinary first commit does.
    claim: Option<Owner>,
}

impl PreparedRedaction {
    /// The request's hash.
    pub fn request(&self) -> Hash {
        self.checked.request_id
    }

    /// The carrier change's id, as the commit writes it.
    pub fn carrier(&self) -> Hash {
        self.checked.carrier_id
    }

    /// The view the carrier is committed to.
    pub fn view(&self) -> &str {
        &self.checked.carrier.view
    }
}

/// The redaction applies of one human landing, checked against the store: each carrier the
/// landing lands, its request and the report hash the apply binds, in request-hash order. Only
/// [`Store::prepare_redaction_apply`] builds one. It is not a serialized kind and grants nothing
/// unchecked: the apply batch's writer validates the batch with the log again before it seals.
#[derive(Debug)]
pub(crate) struct PreparedRedactionApply {
    /// Each request with the report hash its apply binds, in request-hash order.
    requests: Vec<(Hash, Hash)>,
}

impl PreparedRedactionApply {
    /// The apply frames of landing `landing`: one REDACTION_APPLY per request, in request-hash
    /// order, binding the landing, the request and its report hash.
    pub(crate) fn frames(&self, landing: Hash) -> Vec<(u8, Vec<u8>)> {
        self.requests
            .iter()
            .map(|(request, report_hash)| {
                crate::codec::item_new(
                    kinds::REDACTION_APPLY,
                    &RedactionApply {
                        request: *request,
                        landing,
                        report_hash: *report_hash,
                    },
                )
            })
            .collect()
    }
}

/// What a check of a request produced: the inputs, with the carrier's deps as the commit sets
/// them, and the encoded records.
#[derive(Clone, Debug)]
struct Checked {
    carrier: Change,
    carrier_id: Hash,
    request: Redaction,
    request_id: Hash,
    /// The request's frame: its raw kind and payload.
    request_frame: (u8, Vec<u8>),
    /// The supplied residues, as given (for the recheck at commit).
    residues: Vec<RedactionResidue>,
    /// Each distinct residue's frame, in the order supplied.
    residue_frames: Vec<(u8, Vec<u8>)>,
}

/// A read projection overlay: the masks of named, recorded requests that no apply activated.
/// Readers holding one read those objects as projections; the store and the index are unchanged.
#[derive(Debug, Default)]
pub(crate) struct Preview {
    objects: HashMap<(u8, Hash), (Hash, Option<Hash>)>,
    spans: BTreeMap<Location, Hash>,
}

/// How a reader sees one masked object: the request that removed it, its residue, and its order
/// among masks (applied ones by apply location first, then preview ones).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Mask {
    pub(crate) request: Hash,
    pub(crate) residue: Option<Hash>,
    order: (u8, Location),
}

const ORIGIN: Location = Location {
    segment: 0,
    offset: 0,
};

fn location(place: rdy_model::redaction::FramePlace) -> Location {
    Location {
        segment: place.segment,
        offset: place.offset,
    }
}

fn refused(m: String) -> StoreError {
    StoreError::Refused(m)
}

/// The UTF-8 length of a target's selector in the input grammar (`id`, `id@hash`, `blob:hash`,
/// `alias:id@hash`). A foreign version's repo stands for its alias: its 32 hex digits bound the
/// alias's at most 24 characters from above.
pub(crate) fn selector_len(t: &RedactTarget) -> usize {
    match t {
        RedactTarget::AllVersions(id) => id.as_str().len(),
        RedactTarget::Version { id, .. } => id.as_str().len() + 1 + 64,
        RedactTarget::Blob(_) => "blob:".len() + 64,
        RedactTarget::ForeignVersion { id, .. } => 32 + 1 + id.as_str().len() + 1 + 64,
    }
}

/// The index entry of a `REDACTION` frame of raw kind `raw` with hash `hash`: its carrier, every
/// object it removes or names (with the residue of its first span) and every span. A request
/// with a cited version target has its own encoding (`Redaction::encoding`).
pub(crate) fn request_entry(raw: u8, hash: Hash, payload: &[u8]) -> Result<IndexEntry, StoreError> {
    let r: Redaction = crate::codec::decode_record(raw, payload)?;
    Ok(request_entry_of(hash, &r))
}

/// The index entry of the decoded request `r` with hash `hash` (see [`request_entry`]).
pub(crate) fn request_entry_of(hash: Hash, r: &Redaction) -> IndexEntry {
    let mut objects: BTreeMap<(u8, Hash), Option<Hash>> = BTreeMap::new();
    let mut spans = Vec::with_capacity(r.manifest.spans.len());
    for s in &r.manifest.spans {
        objects.entry((s.kind, s.hash)).or_insert(s.residue);
        spans.push(RedactedSpan {
            loc: location(s.place),
            kind: s.kind,
            hash: s.hash,
            len: s.len,
            residue: s.residue,
        });
    }
    for (_, v) in &r.manifest.versions {
        objects.entry((kinds::BLOCK, *v)).or_insert(None);
    }
    for b in &r.manifest.blobs {
        objects.entry((kinds::BLOB_MANIFEST, *b)).or_insert(None);
    }
    IndexEntry::RedactionRequest {
        request: hash,
        carrier: r.carrier,
        objects: objects
            .into_iter()
            .map(|((kind, h), residue)| (kind, h, residue))
            .collect(),
        spans,
    }
}

/// The index entry of a `REDACTION_APPLY` frame with hash `hash` at `loc`.
pub(crate) fn apply_entry(
    hash: Hash,
    loc: Location,
    payload: &[u8],
) -> Result<IndexEntry, StoreError> {
    let a: RedactionApply = decode(payload)?;
    Ok(IndexEntry::RedactionApply {
        apply: hash,
        request: a.request,
        loc,
    })
}

impl StoreReader {
    /// The mask of the object of `kind` with hash `h` as this reader reads: the active mask,
    /// then a preview overlay. None for an object no applied (or previewed) request removed.
    pub(crate) fn mask_of(&self, kind: u8, h: &Hash) -> Result<Option<Mask>, StoreError> {
        if let Some(a) = self.index().redaction_active(kind, h)? {
            return Ok(Some(Mask {
                request: a.request,
                residue: a.residue,
                order: (0, a.at),
            }));
        }
        Ok(self.preview().and_then(|p| {
            p.objects.get(&(kind, *h)).map(|(request, residue)| Mask {
                request: *request,
                residue: *residue,
                order: (1, ORIGIN),
            })
        }))
    }

    /// The request whose mask holds the frame at `loc`, as this reader reads.
    pub(crate) fn mask_at(&self, loc: &Location) -> Result<Option<Hash>, StoreError> {
        if let Some(s) = self.index().redaction_span_at(loc)? {
            return Ok(Some(s.request));
        }
        Ok(self.preview().and_then(|p| p.spans.get(loc).copied()))
    }

    /// The request that removed the object of `kind` with hash `h`, as this reader reads; None
    /// when no applied request did. `has_kind` stays true for such an object.
    pub fn redaction_of(&self, kind: u8, h: &Hash) -> Result<Option<Hash>, StoreError> {
        Ok(self.mask_of(kind, h)?.map(|m| m.request))
    }

    /// Whether this reader may read any object as removed: an active mask row, or a preview.
    /// False means [`StoreReader::redaction_of`] is None for every object.
    pub fn any_removal(&self) -> bool {
        self.index().any_redaction_active() || self.preview().is_some()
    }

    /// The uncovered carriers (D-FNRXT): each change, not itself removed and not a removal's
    /// carrier, with an op that produces a block version an active removal holds, with that
    /// removal's request; once per change (its lowest request), in ascending change order. Such a
    /// change keeps its bytes: a sync applies a removal only to what it covers.
    pub fn uncovered_carriers(&self) -> Result<Vec<(Hash, Hash)>, StoreError> {
        let index = self.index();
        let mut found: std::collections::BTreeMap<Hash, Hash> = std::collections::BTreeMap::new();
        for (version, row) in index.redaction_active_of(kinds::BLOCK)? {
            for change in index.producers(&version)? {
                if index.redaction_active(kinds::CHANGE, &change)?.is_some()
                    || index.redaction_carrier(&change)?.is_some()
                {
                    continue;
                }
                let slot = found.entry(change).or_insert(row.request);
                if row.request < *slot {
                    *slot = row.request;
                }
            }
        }
        Ok(found.into_iter().collect())
    }

    /// The redaction request with hash `h`. Requests are never removed.
    pub fn redaction_request(&self, h: &Hash) -> Result<Redaction, StoreError> {
        self.get_named(kinds::REDACTION, "redaction request", h)
    }

    /// The request that change `h` carries, if it is a carrier.
    pub fn redaction_for_carrier(&self, h: &Hash) -> Result<Option<Hash>, StoreError> {
        self.index().redaction_carrier(h)
    }

    /// The residue with hash `h`.
    pub(crate) fn residue(&self, h: &Hash) -> Result<RedactionResidue, StoreError> {
        self.get_typed(kinds::REDACTION_RESIDUE, h)
    }

    /// The stub of removed block version `version`; `Redacted { request }` (the refusal that
    /// led here) when no residue reads it.
    pub(crate) fn block_projection(
        &self,
        version: &Hash,
        request: Hash,
    ) -> Result<Block, StoreError> {
        let Some(m) = self.mask_of(kinds::BLOCK, version)? else {
            return Err(StoreError::Redacted { request });
        };
        let Some(r) = m.residue else {
            return Err(StoreError::Redacted { request: m.request });
        };
        match self.residue(&r)? {
            RedactionResidue::Block(b) if b.version == *version => Ok(b.stub(m.request)),
            _ => Err(StoreError::Decode(format!(
                "the residue {r} of block version {version} is not that version's"
            ))),
        }
    }

    /// The projection of removed change `h`: its residue with each op's block read by its
    /// original version (the block, or its stub); `Redacted { request }` when no residue reads it.
    pub(crate) fn change_projection(&self, h: &Hash, request: Hash) -> Result<Change, StoreError> {
        let Some(m) = self.mask_of(kinds::CHANGE, h)? else {
            return Err(StoreError::Redacted { request });
        };
        let Some(r) = m.residue else {
            return Err(StoreError::Redacted { request: m.request });
        };
        let c = match self.residue(&r)? {
            RedactionResidue::Change(c) if c.change == *h => c,
            _ => {
                return Err(StoreError::Decode(format!(
                    "the residue {r} of change {h} is not that change's"
                )));
            }
        };
        c.project(|id: &BlockId, version| {
            let b = self.get_block(&version)?;
            if b.id != *id {
                return Err(StoreError::Decode(format!(
                    "change {h}: version {version} is a version of {}, not {id}",
                    b.id
                )));
            }
            Ok(b)
        })
    }

    /// The refusal of a blob read when the blob's manifest or any of its chunks is masked: the
    /// request of the earliest authorizing apply in log order.
    pub(crate) fn blob_mask(
        &self,
        h: &Hash,
        m: &BlobManifest,
    ) -> Result<Option<StoreError>, StoreError> {
        if !self.index().any_redaction_active() && self.preview().is_none() {
            return Ok(None);
        }
        let mut first = self.mask_of(kinds::BLOB_MANIFEST, h)?;
        for c in &m.chunks {
            if let Some(mask) = self.mask_of(kinds::BLOB_CHUNK, c)?
                && first.is_none_or(|f| mask.order < f.order)
            {
                first = Some(mask);
            }
        }
        Ok(first.map(|m| StoreError::Redacted { request: m.request }))
    }

    /// Refuses a change that holds a read projection, before anything is serialized: a projected
    /// change or block whose marker names a request that removed it is `Redacted`; a forged or
    /// unmatched marker is `ProjectedWrite`.
    pub(crate) fn refuse_projection(&self, change: &Change) -> Result<(), StoreError> {
        if let Some(orig) = change.redacted_id() {
            let request = match self.mask_of(kinds::CHANGE, &orig)? {
                Some(m) => Some(m.request),
                None => self
                    .index()
                    .redaction_requests_naming(kinds::CHANGE, &orig)?
                    .first()
                    .copied(),
            };
            return Err(match request {
                Some(request) => StoreError::Redacted { request },
                None => StoreError::ProjectedWrite,
            });
        }
        for op in &change.ops {
            if let rdy_model::Op::Create { block } | rdy_model::Op::Update { block, .. } = op {
                self.refuse_block_projection(block)?;
            }
        }
        Ok(())
    }

    /// Refuses a block that is a read projection, before it is serialized: `Redacted` when its
    /// marker names a request that removed that version, `ProjectedWrite` otherwise.
    pub(crate) fn refuse_block_projection(&self, block: &Block) -> Result<(), StoreError> {
        let Some(id) = &block.read_identity else {
            return Ok(());
        };
        let named = self
            .index()
            .redaction_requests_naming(kinds::BLOCK, &id.version)?
            .contains(&id.request);
        Err(if named {
            StoreError::Redacted {
                request: id.request,
            }
        } else {
            StoreError::ProjectedWrite
        })
    }

    /// Refuses `items` when one would bring back what the active mask removed (`Redacted`, naming
    /// the request): an item whose hash the mask holds under any kind, or a `CHANGE` that embeds
    /// a removed block version, with or without its own `BLOCK` frame. Reads nothing when the
    /// mask is empty. A `CHANGE` payload that does not decode is refused as the index would
    /// refuse it.
    pub(crate) fn refuse_removed(&self, items: &[(u8, Vec<u8>)]) -> Result<(), StoreError> {
        if !self.index().any_redaction_active() {
            return Ok(());
        }
        let mut hashes: Vec<Hash> = items.iter().map(|(_, p)| Hash::of(p)).collect();
        for (kind, payload) in items {
            if crate::codec::logical_kind(*kind) == kinds::CHANGE {
                let change: Change = crate::codec::decode_record(*kind, payload)?;
                for op in &change.ops {
                    if let rdy_model::Op::Create { block } | rdy_model::Op::Update { block, .. } =
                        op
                    {
                        hashes.push(block.version_hash());
                    }
                }
            }
        }
        match self.index().redaction_active_hit(&hashes)? {
            Some((_, request)) => Err(StoreError::Redacted { request }),
            None => Ok(()),
        }
    }

    /// Calls `callback(location, frame, next)` for every frame in `[from, upto)`, batch markers
    /// included, continuing through segment rolls: a frame the active mask holds is
    /// [`StoredFrame::Dropped`] and never hands out its payload; every other frame is
    /// [`StoredFrame::Present`]. A masked frame whose header disagrees with its span is
    /// `RedactionCorrupt` at its location. `upto` comes from the writer, as for
    /// `for_each_frame_from`. A preview overlay plays no part: the walk reads the log's own
    /// authorization.
    pub fn for_each_record_from(
        &self,
        from: Location,
        upto: Location,
        mut callback: impl for<'a> FnMut(Location, StoredFrame<'a>, Location) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.refuse_pending()?;
        let spans = self.index().redaction_spans_in(from, upto)?;
        let holes = crate::store::holes_of(&spans);
        // a masked frame is read by its header alone: its payload (zero once erased) is never
        // read, hashed or handed out
        self.segments()
            .for_each_view_from(from, upto, &holes, |loc, v, next| {
                crate::store::count_frame_read();
                match (spans.get(&loc), v.payload) {
                    (None, Some(payload)) => callback(
                        loc,
                        StoredFrame::Present {
                            kind: v.kind,
                            hash: v.hash,
                            payload,
                        },
                        next,
                    ),
                    (Some(s), None) => callback(
                        loc,
                        StoredFrame::Dropped {
                            kind: v.kind,
                            hash: v.hash,
                            len: s.span.len,
                            apply: s.apply,
                            residue: s.span.residue,
                        },
                        next,
                    ),
                    // a masked frame whose header no longer names its span
                    _ => Err(StoreError::corrupt_at(loc)),
                }
            })
    }
}

impl Store {
    /// Checks a redaction request against the store and returns it ready to commit. Writes
    /// nothing. The checks:
    ///
    /// - the carrier is a new, zero-op change with no justification, the message
    ///   `Request content removal.` and default links, by the request's actor; the request names
    ///   it by the id the commit gives it; no request names it yet;
    /// - the bounds: 1 to 256 targets, 256 bytes per selector, 100000 selected objects, 16777216
    ///   bytes per record, 1000000 scanned frames and 2147483648 scanned bytes;
    /// - every manifest version is a stored block version of its id, every blob a stored blob
    ///   manifest, and the targets and the manifest agree;
    /// - every span, in strictly ascending location order, names an intact frame of a removable
    ///   kind with its kind, hash and length, of a selected version, a change producing one or a
    ///   chunk of a selected blob; a block or change span names the residue the store derives
    ///   from that frame, and a change residue's untargeted versions are stored blocks; a frame an
    ///   earlier apply removed keeps its recorded span;
    /// - every intact frame of a selected object is a span, and every supplied residue is named.
    ///
    /// A span that fails is `RedactionCorrupt` at the span's claimed location (a missing span at
    /// the unlisted frame's); a request that fails otherwise is `Refused`, a bound
    /// `RedactionLimit`, a projected carrier `ProjectedWrite`.
    pub fn prepare_redaction(
        &self,
        carrier: &Change,
        request: &Redaction,
        residues: &[RedactionResidue],
    ) -> Result<PreparedRedaction, StoreError> {
        self.prepare_redaction_claiming(carrier, request, residues, None)
    }

    /// [`Store::prepare_redaction`], where the carrier's view commit claims its view for `claim`
    /// exactly as an ordinary commit's claim does: a view with no head is created owned by it,
    /// an unowned head becomes owned by it. The caller computes the claim by its own ownership
    /// rules, as for any commit.
    pub fn prepare_redaction_claiming(
        &self,
        carrier: &Change,
        request: &Redaction,
        residues: &[RedactionResidue],
        claim: Option<Owner>,
    ) -> Result<PreparedRedaction, StoreError> {
        let checked = self.check_redaction(carrier, request, residues, false)?;
        // the view takes the commit (a closed view refuses it), checked now as at commit
        let c = &checked.carrier;
        self.commit_parts(
            &c.view,
            vec![c.clone()],
            &|_| None,
            &[],
            claim.clone(),
            &c.provenance,
        )?;
        Ok(PreparedRedaction { checked, claim })
    }

    /// Writes a prepared request as one batch: its residues, the carrier, the request, then the
    /// carrier's view commit (through the view commit writer). It first checks the request again:
    /// a source version or span that changed since preparation is `RedactionStale`, and nothing
    /// is written. Removes nothing. Returns the request's hash.
    pub fn commit_redaction(&mut self, prepared: PreparedRedaction) -> Result<Hash, StoreError> {
        self.ensure_writable()?;
        let claim = prepared.claim;
        let p = prepared.checked;
        let checked = match self.check_redaction(&p.carrier, &p.request, &p.residues, true) {
            Err(StoreError::RedactionCorrupt { .. }) => return Err(StoreError::RedactionStale),
            r => r?,
        };
        if checked.carrier_id != p.carrier_id || checked.request_id != p.request_id {
            return Err(StoreError::RedactionStale);
        }
        let committer = checked.carrier.provenance.clone();
        let view = checked.carrier.view.clone();
        let parts = self.commit_parts(
            &view,
            vec![checked.carrier.clone()],
            &|_| None,
            &[],
            claim,
            &committer,
        )?;
        let mut items: Vec<(u8, Vec<u8>)> = checked.residue_frames;
        let carrier_pos = items.len() + parts.placed[0].1;
        items.extend(parts.changes);
        items.push(checked.request_frame);
        items.extend(parts.views);
        let written = self.write_guarded(items)?;
        if written[carrier_pos] != checked.carrier_id {
            return Err(StoreError::Decode(format!(
                "carrier id mismatch: the request names {}, written {}",
                checked.carrier_id, written[carrier_pos]
            )));
        }
        Ok(checked.request_id)
    }

    /// A reader that reads the named recorded requests as if they were applied: their checked
    /// masks overlay the active mask for block, change and blob reads. The hashes are sorted and
    /// deduplicated; an unknown request is `NotFound`, a span whose frame no longer matches is
    /// `RedactionCorrupt` at it. It changes neither the index nor the redaction epoch, and it
    /// cannot write, seal or erase.
    pub fn redaction_preview_reader(&self, requests: &[Hash]) -> Result<StoreReader, StoreError> {
        let mut requests = requests.to_vec();
        requests.sort();
        requests.dedup();
        let mut preview = Preview::default();
        for r in &requests {
            if !self.has_kind(kinds::REDACTION, r)? {
                return Err(StoreError::NotFound(*r));
            }
            let (objects, spans) = self.index().redaction_request_items(r)?;
            for s in spans {
                if self.index().redaction_span_at(&s.loc)?.is_none() {
                    let (kind, hash, payload) = self
                        .segments()
                        .read_hashed(s.loc)
                        .map_err(|_| StoreError::corrupt_at(s.loc))?;
                    if crate::codec::logical_kind(kind) != s.kind
                        || hash != s.hash
                        || payload.len() != s.len as usize
                    {
                        return Err(StoreError::corrupt_at(s.loc));
                    }
                }
                preview.spans.entry(s.loc).or_insert(*r);
            }
            for (kind, h, residue) in objects {
                preview.objects.entry((kind, h)).or_insert((*r, residue));
            }
        }
        Ok(self.reader_with_preview(Arc::new(preview)))
    }

    /// The checks of `prepare_redaction`, and the encoded records. `at_commit` is the recheck of
    /// `commit_redaction`: a target set that grew since preparation is `RedactionStale` there,
    /// where preparation refuses an incomplete one.
    fn check_redaction(
        &self,
        carrier: &Change,
        request: &Redaction,
        residues: &[RedactionResidue],
        at_commit: bool,
    ) -> Result<Checked, StoreError> {
        // 1. the carrier
        if carrier.is_projection() {
            return Err(StoreError::ProjectedWrite);
        }
        if !carrier.ops.is_empty()
            || carrier.justification.is_some()
            || carrier.message != CARRIER_MESSAGE
            || carrier.links != ChangeLinks::default()
        {
            return Err(refused(format!(
                "a redaction carrier is a change with no ops, no justification, the message {CARRIER_MESSAGE:?} and default links"
            )));
        }
        if request.actor != carrier.provenance {
            return Err(refused(
                "the redaction request's actor is not its carrier's provenance".into(),
            ));
        }
        let mut carrier = carrier.clone();
        let view = carrier.view.clone();
        let (frames, pos) = self.change_frames(&mut carrier, Some(&view), &[])?;
        let carrier_id = Hash::of(&frames[pos].1);
        if request.carrier != carrier_id {
            return Err(refused(format!(
                "the redaction request names carrier {}, but the carrier's id is {carrier_id}",
                request.carrier
            )));
        }
        if let Some(r) = self.redaction_for_carrier(&carrier_id)? {
            return Err(refused(format!(
                "change {carrier_id} already carries redaction request {r}"
            )));
        }
        if self.has_kind(kinds::CHANGE, &carrier_id)? {
            return Err(refused(format!(
                "change {carrier_id} is already stored: a carrier is a new change"
            )));
        }
        // 2. the bounds, and the records' encodings
        check_bounds(request)?;
        let too_big = || StoreError::RedactionLimit {
            limit: limit::RECORD,
        };
        let mut buf = record_buffer().map_err(|_| too_big())?;
        // each record framed in its kind's latest encoding (`crate::codec`), a request with a
        // cited version target in its own (`Redaction::encoding`); its id is the frame's hash
        let request_frame = crate::codec::frame(
            kinds::REDACTION,
            request.encoding(),
            encode_into(request, &mut buf)
                .map_err(|_| too_big())?
                .to_vec(),
        )
        .map_err(|e| refused(format!("the redaction request does not frame: {e}")))?;
        let request_id = Hash::of(&request_frame.1);
        // a supplied residue is a new one: it is written, and checked, in the encoding its value
        // chooses (`RedactionResidue::encoding`: 2 for a port's residue, else the latest)
        let mut supplied: HashMap<Hash, (&RedactionResidue, u16)> = HashMap::new();
        let mut residue_frames = vec![];
        for r in residues {
            let encoding = r.encoding();
            let bytes = r.body_into(&mut buf).map_err(|_| too_big())?;
            let frame = crate::codec::frame(kinds::REDACTION_RESIDUE, encoding, bytes.to_vec())
                .map_err(|e| refused(format!("a redaction residue does not frame: {e}")))?;
            let h = Hash::of(&frame.1);
            if supplied.insert(h, (r, encoding)).is_none() {
                residue_frames.push(frame);
            }
        }
        drop(buf);
        let boundary = Boundary::Prepare { at_commit };
        // 3. the manifest's selection, and the targets
        let sel = self.check_selection(request)?;
        // 4. each span
        let (listed, named) = self.check_spans(request, &sel, &supplied, boundary)?;
        if let Some(h) = supplied.keys().find(|h| !named.contains(h)) {
            return Err(refused(format!("residue {h} is named by no span")));
        }
        // 5. every physical copy is listed
        self.check_coverage(request, &sel, &listed, boundary)?;
        Ok(Checked {
            carrier,
            carrier_id,
            request: request.clone(),
            request_id,
            request_frame,
            residues: residues.to_vec(),
            residue_frames,
        })
    }
}

/// Where a manifest is checked: at preparation (and, `at_commit`, its recheck in
/// `commit_redaction`), or at the apply of a request recorded at `request`.
#[derive(Clone, Copy, Debug)]
enum Boundary {
    Prepare { at_commit: bool },
    Apply { request: Location },
}

/// What a request's manifest selects, resolved against the store: the selected versions, the
/// stored changes that produce one, and the chunks of the selected blobs.
struct Selection {
    versions: HashSet<Hash>,
    changes: HashSet<Hash>,
    chunks: HashSet<Hash>,
}

impl Selection {
    /// Whether the frame of `kind` with hash `h` holds selected content.
    fn holds(&self, kind: u8, h: &Hash) -> bool {
        match crate::codec::logical_kind(kind) {
            kinds::BLOCK => self.versions.contains(h),
            kinds::CHANGE => self.changes.contains(h),
            kinds::BLOB_CHUNK => self.chunks.contains(h),
            _ => false,
        }
    }
}

/// The bounds a request's targets and selection keep: 1 to 256 targets, 256 bytes per selector,
/// 100000 selected objects.
pub(crate) fn check_bounds(request: &Redaction) -> Result<(), StoreError> {
    if request.targets.is_empty() {
        return Err(refused(
            "a redaction request names at least one target".into(),
        ));
    }
    if request.targets.len() > MAX_TARGETS {
        return Err(StoreError::RedactionLimit {
            limit: limit::TARGETS,
        });
    }
    if request
        .targets
        .iter()
        .any(|t| selector_len(t) > MAX_TARGET_BYTES)
    {
        return Err(StoreError::RedactionLimit {
            limit: limit::TARGET_BYTES,
        });
    }
    let m = &request.manifest;
    if m.versions
        .len()
        .checked_add(m.blobs.len())
        .is_none_or(|n| n > MAX_SELECTED)
    {
        return Err(StoreError::RedactionLimit {
            limit: limit::SELECTED,
        });
    }
    Ok(())
}

/// Whether residue `r` is the residue of a span of `kind` over the frame with hash `h`.
pub(crate) fn residue_names(r: &RedactionResidue, kind: u8, h: &Hash) -> bool {
    let kind = crate::codec::logical_kind(kind);
    match r {
        RedactionResidue::Block(b) => kind == kinds::BLOCK && b.version == *h,
        RedactionResidue::Change(c) => kind == kinds::CHANGE && c.change == *h,
    }
}

/// The encoding of the removed frame a residue names (`source_encoding`): a block residue's is
/// 0, or BLOCK's optional encoding for a block with a foreign part (repo links: a block that
/// cites, local or delivered); a change residue's 0 through CHANGE's newest (its optional one
/// embeds such a block). None for a residue whose source encoding this registry does not
/// permit.
pub(crate) fn source_encoding(r: &RedactionResidue) -> Option<u16> {
    let (kind, encoding) = match r {
        RedactionResidue::Block(b) => (kinds::BLOCK, b.source_encoding),
        RedactionResidue::Change(c) => (kinds::CHANGE, c.source_encoding),
    };
    (encoding <= crate::codec::newest(kind)).then_some(encoding)
}

/// The source encoding residue `r` records, as it is written (whether this registry permits
/// it or not: [`source_encoding`] judges that).
pub(crate) fn recorded_source_encoding(r: &RedactionResidue) -> u16 {
    match r {
        RedactionResidue::Block(b) => b.source_encoding,
        RedactionResidue::Change(c) => c.source_encoding,
    }
}

/// Whether raw kind `raw` of a removed frame is the raw kind its span of logical kind `kind` and
/// its residue give: the residue's source encoding decides the version marker (no residue: a
/// blob chunk, encoding 0).
pub(crate) fn marker_agrees(raw: u8, kind: u8, residue: Option<&RedactionResidue>) -> bool {
    let encoding = match residue {
        Some(r) => match source_encoding(r) {
            Some(e) => e,
            None => return false,
        },
        None => 0,
    };
    raw == crate::codec::raw_kind(kind, encoding)
}

/// Whether residue `r`, stored in encoding `encoding`, is exactly the residue the store derives
/// from the intact payload `payload` of a frame of raw kind `raw`: a block's identity facts, or
/// a change's id, audit fields, dependencies and every op in order, each naming its block by
/// version. Shared by the checked preparation and apply (`check_spans`) and the open's
/// authorization bootstrap, so no path accepts a residue that would replay other history than
/// the original. A payload that does not decode, or is not its record's canonical encoding, has
/// no residue.
///
/// The residue's encoding decides the one derivation of a block residue's content hash
/// (`crate::codec::REGISTERED`): encoding 1 holds the content-2 hash, encoding 0 the content-1
/// hash an rdy before content-2 recorded ([`rdy_model::encoding::legacy_content_1_hash`]).
/// Encoding 2 holds only a port's residue, and a port's residue only encoding 2: its source
/// (`ported_from`) is compared with the rest. The whole residue is compared, its content hash and
/// source encoding included: the frame's raw kind and its version prefix must be the source
/// encoding's ([`marker_agrees`]). Any other residue encoding has no residue.
pub(crate) fn residue_matches(
    raw: u8,
    payload: &[u8],
    r: &RedactionResidue,
    encoding: u16,
) -> bool {
    // the content hash a block residue of this encoding holds
    let content: fn(&Block) -> Hash = match encoding {
        0 => rdy_model::encoding::legacy_content_1_hash,
        1 | 2 => Block::content_hash,
        _ => return false,
    };
    // a port's residue is encoding 2 alone (it has no encoding 0 or 1), and 2 is a port's alone
    let ported = r.encoding() == rdy_model::encoding::RESIDUE_PORT_ENCODING;
    if ported != (encoding == rdy_model::encoding::RESIDUE_PORT_ENCODING) {
        return false;
    }
    if !marker_agrees(raw, crate::codec::logical_kind(raw), Some(r)) {
        return false;
    }
    // the frame's body, by its encoding (`crate::codec`): the residue derives from it
    let Ok(o) = crate::codec::split(raw, payload) else {
        return false;
    };
    if source_encoding(r) != Some(o.version) {
        return false;
    }
    match (o.kind, r) {
        (kinds::BLOCK, RedactionResidue::Block(res)) => crate::codec::decode_split::<Block>(&o)
            .is_ok_and(|b| {
                crate::codec::is_canonical(&o, &b)
                    && *res
                        == BlockResidue {
                            content_hash: content(&b),
                            ..BlockResidue::of(&b)
                        }
            }),
        (kinds::CHANGE, RedactionResidue::Change(res)) => crate::codec::decode_split::<Change>(&o)
            .is_ok_and(|c| crate::codec::is_canonical(&o, &c) && *res == ChangeResidue::of(&c)),
        _ => false,
    }
}

/// The versions a change residue's ops write (creates and updates), in op order.
pub(crate) fn residual_versions(c: &ChangeResidue) -> impl Iterator<Item = &Hash> {
    c.ops.iter().filter_map(|op| match op {
        ResidualOp::Create { version, .. } | ResidualOp::Update { version, .. } => Some(version),
        ResidualOp::Delete { .. } => None,
    })
}

/// The `(id, version)` pairs a change residue's ops write (creates and updates), in op order.
pub(crate) fn residual_refs(c: &ChangeResidue) -> impl Iterator<Item = (&BlockId, &Hash)> {
    c.ops.iter().filter_map(|op| match op {
        ResidualOp::Create { id, version } | ResidualOp::Update { id, version, .. } => {
            Some((id, version))
        }
        ResidualOp::Delete { .. } => None,
    })
}

/// A manifest's versions and blobs are each in strictly ascending (canonical) order.
pub(crate) fn manifest_in_order(m: &rdy_model::redaction::RedactionManifest) -> bool {
    !(m.versions.windows(2).any(|w| w[0] >= w[1]) || m.blobs.windows(2).any(|w| w[0] >= w[1]))
}

/// The selector expansion rule of a request, shared by the checked preparation and apply
/// (`check_selection`) and the open's authorization bootstrap: every target selects something
/// the manifest lists (an all-versions target a version of its id, a version target or a cited
/// version target (repo links) that version of its id, a blob target that blob), and every
/// manifest version and blob is selected by a target. That every listed version is a stored version of its id, and that an
/// all-versions target lists every stored version, each path checks against its own view of the
/// log. The error is the refusal's text.
pub(crate) fn targets_agree(request: &Redaction) -> Result<(), String> {
    let m = &request.manifest;
    for t in &request.targets {
        let found = match t {
            RedactTarget::AllVersions(id) => m.versions.iter().any(|(i, _)| i == id),
            RedactTarget::Version { id, version } => {
                m.versions.binary_search(&(id.clone(), *version)).is_ok()
            }
            RedactTarget::Blob(h) => m.blobs.binary_search(h).is_ok(),
            RedactTarget::ForeignVersion { id, version, .. } => {
                m.versions.binary_search(&(id.clone(), *version)).is_ok()
            }
        };
        if !found {
            return Err(format!(
                "a redaction target selects nothing the manifest lists: {t:?}"
            ));
        }
    }
    for (id, v) in &m.versions {
        let covered = request.targets.iter().any(|t| match t {
            RedactTarget::AllVersions(i) => i == id,
            RedactTarget::Version { id: i, version }
            | RedactTarget::ForeignVersion { id: i, version, .. } => i == id && version == v,
            RedactTarget::Blob(_) => false,
        });
        if !covered {
            return Err(format!(
                "the manifest lists version {id}@{v}, which no target selects"
            ));
        }
    }
    for b in &m.blobs {
        if !request
            .targets
            .iter()
            .any(|t| matches!(t, RedactTarget::Blob(h) if h == b))
        {
            return Err(format!(
                "the manifest lists blob {b}, which no target selects"
            ));
        }
    }
    Ok(())
}

/// The immutable checks of a request's manifest, shared by preparation and apply.
impl Store {
    /// The manifest's selection against the store, and its agreement with the targets: canonical
    /// order; every version a stored block version of its id; every blob a stored blob manifest;
    /// every target selecting something the manifest lists; every manifest object selected by a
    /// target. Any failure is `Refused`.
    fn check_selection(&self, request: &Redaction) -> Result<Selection, StoreError> {
        let m = &request.manifest;
        if !manifest_in_order(m) {
            return Err(refused(
                "the manifest's versions and blobs are not in canonical order".into(),
            ));
        }
        let mut versions: HashSet<Hash> = HashSet::new();
        for (id, v) in &m.versions {
            if !self.has_kind(kinds::BLOCK, v)? {
                return Err(refused(format!("{v} is not a stored block version")));
            }
            let b = self.get_block(v)?;
            if b.id != *id {
                return Err(refused(format!(
                    "version {v} belongs to another block, not {id}"
                )));
            }
            versions.insert(*v);
        }
        let mut chunks: HashSet<Hash> = HashSet::new();
        for b in &m.blobs {
            if !self.has_kind(kinds::BLOB_MANIFEST, b)? {
                return Err(refused(format!("{b} is not a blob manifest")));
            }
            let manifest: BlobManifest = self.get_typed(kinds::BLOB_MANIFEST, b)?;
            chunks.extend(manifest.chunks);
        }
        targets_agree(request).map_err(refused)?;
        self.check_cited(request)?;
        let mut changes: HashSet<Hash> = HashSet::new();
        for v in &versions {
            changes.extend(self.producers(v)?);
        }
        Ok(Selection {
            versions,
            changes,
            chunks,
        })
    }

    /// Each cited version target (repo links, D-CN4QJ) names a version only the foreign copy
    /// holds: a delivery of its repo held it under its id, and no local change produces it, so
    /// every frame of it is a foreign occurrence and the removal reaches no local content. Any
    /// failure is `Refused`.
    fn check_cited(&self, request: &Redaction) -> Result<(), StoreError> {
        let cited: Vec<(&RepoId, &BlockId, &Hash)> = request
            .targets
            .iter()
            .filter_map(|t| match t {
                RedactTarget::ForeignVersion { repo, id, version } => Some((repo, id, version)),
                _ => None,
            })
            .collect();
        if cited.is_empty() {
            return Ok(());
        }
        let mut held: HashSet<(RepoId, BlockId, Hash)> = HashSet::new();
        let reader = self.reader();
        reader.for_each_object_of(kinds::FOREIGN, |h| {
            let e = reader.foreign_entry(&h)?;
            if let rdy_model::foreign::ForeignEvent::Delivery { added, changed, .. } = e.event {
                for v in added.into_iter().chain(changed) {
                    if cited.iter().any(|(_, _, c)| **c == v.version) {
                        held.insert((e.repo, v.id, v.version));
                    }
                }
            }
            Ok(())
        })?;
        for (repo, id, version) in cited {
            if !held.contains(&(*repo, id.clone(), *version)) {
                return Err(refused(format!(
                    "cited version {repo}:{id}@{version} is not a version a delivery of {repo} holds"
                )));
            }
            if !self.producers(version)?.is_empty() {
                return Err(refused(format!(
                    "cited version {repo}:{id}@{version} is local content too: a local change writes it"
                )));
            }
        }
        Ok(())
    }

    /// Each span of the manifest, in strictly ascending location order (and, at apply, before
    /// the request): an intact frame of a removable kind with the span's kind, hash and length,
    /// holding selected content, or the same span an earlier apply removed. A block or change
    /// span names the residue of exactly that frame, from `residues`; a change residue's
    /// untargeted versions stay readable from a stored block (intact, or a projection an earlier
    /// apply authorized), so zeroing the change destroys no other content. A chunk span names
    /// no residue. Any failure is `RedactionCorrupt` at the span. Returns the listed locations
    /// and the residues the spans name.
    fn check_spans(
        &self,
        request: &Redaction,
        sel: &Selection,
        residues: &HashMap<Hash, (&RedactionResidue, u16)>,
        boundary: Boundary,
    ) -> Result<(BTreeSet<Location>, HashSet<Hash>), StoreError> {
        let mut listed: BTreeSet<Location> = BTreeSet::new();
        let mut named: HashSet<Hash> = HashSet::new();
        let mut prev: Option<Location> = None;
        for span in &request.manifest.spans {
            let at = location(span.place);
            let corrupt = || StoreError::corrupt_at(at);
            if prev.is_some_and(|p| p >= at) {
                return Err(corrupt());
            }
            prev = Some(at);
            if let Boundary::Apply { request } = boundary
                && at >= request
            {
                return Err(corrupt());
            }
            if !is_removable(span.kind) || !sel.holds(span.kind, &span.hash) {
                return Err(corrupt());
            }
            let residue = span.residue.and_then(|r| residues.get(&r).copied());
            if residue.is_some_and(|(r, _)| !residue_names(r, span.kind, &span.hash)) {
                return Err(corrupt());
            }
            match self.index().redaction_span_at(&at)? {
                // removed by an earlier apply: its recorded span
                Some(active) => {
                    let s = active.span;
                    if (s.kind, s.hash, s.len, s.residue)
                        != (span.kind, span.hash, span.len, span.residue)
                    {
                        return Err(corrupt());
                    }
                    if let Some(r) = span.residue
                        && residue.is_none()
                        && !self.has_kind(kinds::REDACTION_RESIDUE, &r)?
                    {
                        return Err(corrupt());
                    }
                }
                None => {
                    let (kind, hash, payload) =
                        self.segments().read_hashed(at).map_err(|_| corrupt())?;
                    if crate::codec::logical_kind(kind) != span.kind
                        || hash != span.hash
                        || payload.len() != span.len as usize
                    {
                        return Err(corrupt());
                    }
                    match (span.kind, residue) {
                        // the residue keeps the frame's own hash: a payload that decodes but is
                        // not its record's canonical encoding cannot be given one
                        (kinds::BLOCK, Some((res @ RedactionResidue::Block(_), encoding))) => {
                            if !residue_matches(kind, &payload, res, encoding) {
                                return Err(corrupt());
                            }
                        }
                        (kinds::CHANGE, Some((res @ RedactionResidue::Change(c), encoding))) => {
                            if !residue_matches(kind, &payload, res, encoding) {
                                return Err(corrupt());
                            }
                            for version in residual_versions(c) {
                                if !sel.versions.contains(version)
                                    && !self.has_kind(kinds::BLOCK, version)?
                                {
                                    return Err(corrupt());
                                }
                            }
                        }
                        (kinds::BLOB_CHUNK, None)
                            if span.residue.is_none() && kind == kinds::BLOB_CHUNK => {}
                        _ => return Err(corrupt()),
                    }
                }
            }
            if let Some(r) = span.residue {
                named.insert(r);
            }
            listed.insert(at);
        }
        Ok((listed, named))
    }

    /// Every physical copy of selected content is listed: a walk of the whole log (its open
    /// held batch included) finds every intact BLOCK frame of a selected version, CHANGE frame
    /// of a producing change and BLOB_CHUNK frame of a selected chunk, duplicates included, and
    /// each must be a listed span. Every listed span is a frame of the log (never a place inside
    /// one), every chunk has a frame, and an all-versions target lists every stored version of
    /// its id.
    ///
    /// An unlisted copy is `RedactionCorrupt` at it, except at apply when the copy follows the
    /// request: then the request is `RedactionStale`, as is a grown all-versions target at
    /// commit or apply (preparation refuses an incomplete one).
    fn check_coverage(
        &self,
        request: &Redaction,
        sel: &Selection,
        listed: &BTreeSet<Location>,
        boundary: Boundary,
    ) -> Result<(), StoreError> {
        let all_ids: HashSet<&BlockId> = request
            .targets
            .iter()
            .filter_map(|t| match t {
                RedactTarget::AllVersions(id) => Some(id),
                _ => None,
            })
            .collect();
        let mut stored: BTreeSet<(BlockId, Hash)> = BTreeSet::new();
        let mut frames = 0u64;
        let mut bytes = 0u64;
        let mut seen_chunks: HashSet<Hash> = HashSet::new();
        let mut at_frames: BTreeSet<Location> = BTreeSet::new();
        self.for_each_record_from(ORIGIN, self.log_end(), |loc, frame, _| {
            frames += 1;
            if frames > MAX_SCANNED_FRAMES {
                return Err(StoreError::RedactionLimit {
                    limit: limit::FRAMES,
                });
            }
            let (kind, hash, len, present) = match frame {
                StoredFrame::Present {
                    kind,
                    hash,
                    payload,
                } => (kind, hash, payload.len() as u64, true),
                StoredFrame::Dropped {
                    kind, hash, len, ..
                } => (kind, hash, u64::from(len), false),
            };
            bytes = bytes
                .checked_add(HEADER + len)
                .filter(|b| *b <= MAX_SCANNED_BYTES)
                .ok_or(StoreError::RedactionLimit {
                    limit: limit::BYTES,
                })?;
            if kind == kinds::BLOB_CHUNK && sel.chunks.contains(&hash) {
                seen_chunks.insert(hash);
            }
            if listed.contains(&loc) {
                at_frames.insert(loc);
            }
            if present && sel.holds(kind, &hash) && !listed.contains(&loc) {
                return Err(match boundary {
                    Boundary::Apply { request } if loc > request => StoreError::RedactionStale,
                    _ => StoreError::corrupt_at(loc),
                });
            }
            if crate::codec::logical_kind(kind) == kinds::BLOCK && !all_ids.is_empty() {
                // the version's id: from the payload, or from the stub of a removed version; a
                // payload that is no block is a version of no id
                let id = match frame {
                    StoredFrame::Present { payload, .. } => {
                        crate::codec::decode_record::<Block>(kind, payload).ok()
                    }
                    StoredFrame::Dropped { .. } => Some(self.get_block(&hash)?),
                }
                .map(|b| b.id);
                if let Some(id) = id
                    && all_ids.contains(&id)
                {
                    stored.insert((id, hash));
                }
            }
            Ok(())
        })?;
        if let Some(at) = listed.iter().find(|l| !at_frames.contains(l)) {
            return Err(StoreError::corrupt_at(*at));
        }
        let m = &request.manifest;
        if let Some((id, v)) = stored
            .iter()
            .find(|iv| m.versions.binary_search(iv).is_err())
        {
            return Err(match boundary {
                Boundary::Prepare { at_commit: false } => refused(format!(
                    "target {id} selects every stored version of it, but the manifest omits {id}@{v}"
                )),
                _ => StoreError::RedactionStale,
            });
        }
        if let Some(c) = sel.chunks.iter().find(|c| !seen_chunks.contains(c)) {
            return Err(refused(format!(
                "chunk {c} of a selected blob has no chunk frame"
            )));
        }
        Ok(())
    }
}

impl Store {
    /// The redaction applies of a landing, checked at the store boundary before anything is
    /// written. `landing` is the record about to be written; `view` and `included` are the
    /// proposing view and its included changes before the landing; `accept` is the landing's
    /// acceptance change, if any. None when the landing lands no carrier.
    ///
    /// The carriers are found from the landing's changes and the derived carrier-to-request map.
    /// The landing's `checks` must be exactly their requests, sorted and without repeats (empty
    /// with no carrier), or `Refused`. Then, for every carrier:
    ///
    /// - the landing is a person's approval (the closed test of O19: an Approver, and either
    ///   Local with no relay fields or Relayed with both), or `RedactionHuman`;
    /// - the carrier is a change of the proposing view and in its history, or `Refused`;
    /// - its request names it, decodes to its own hash, and it and its residues were sealed in an
    ///   earlier batch (never the held batch now open), or `Refused`;
    /// - the request's bounds, and its targets and manifest agree, as preparation checks them
    ///   (`Refused`, or `RedactionLimit`);
    /// - every span is strictly ascending, before the request, a removable frame of selected
    ///   content whose header holds the span's kind, hash and length (or the same span an
    ///   earlier apply removed); a block or change span names a residue stored before the
    ///   request that is exactly that frame's, and a change residue's untargeted versions stay
    ///   readable from a stored block; or `RedactionCorrupt` at the span;
    /// - every intact physical copy of selected content in the log, duplicates included, is a
    ///   span: an unlisted copy before the request is `RedactionCorrupt` at it, one after it
    ///   (or a grown all-versions target, or an acceptance change that writes a manifest
    ///   version) is `RedactionStale`: the copy would keep the content.
    pub(crate) fn prepare_redaction_apply(
        &self,
        view: &str,
        included: &[Hash],
        landing: &LandingRecord,
        accept: Option<&Change>,
    ) -> Result<Option<PreparedRedactionApply>, StoreError> {
        let mut found = vec![];
        for c in &landing.changes {
            if let Some(r) = self.redaction_for_carrier(c)? {
                found.push((*c, r));
            }
        }
        // the landing names exactly its requests, sorted (until M3d defines check-result
        // objects, every entry of `checks` is a request)
        let mut named: Vec<Hash> = found.iter().map(|(_, r)| *r).collect();
        named.sort();
        named.dedup();
        if landing.checks != named {
            return Err(refused(format!(
                "a landing must name exactly the redaction requests it applies in checks, sorted: it names {:?} and applies {named:?}",
                landing.checks
            )));
        }
        if found.is_empty() {
            return Ok(None);
        }
        if !crate::redaction_io::human_approval(landing) {
            return Err(StoreError::RedactionHuman);
        }
        // the open batch's objects by logical kind: a residue of any encoding (`crate::codec`)
        let open: HashSet<(u8, Hash)> = self
            .open_batch()
            .map(|f| {
                f.iter()
                    .map(|(k, h)| (crate::codec::logical_kind(*k), *h))
                    .collect()
            })
            .unwrap_or_default();
        let mut buf = record_buffer().map_err(|_| StoreError::RedactionLimit {
            limit: limit::RECORD,
        })?;
        let mut requests = Vec::with_capacity(found.len());
        for (carrier, request) in found {
            let report =
                self.check_apply(view, included, carrier, request, &open, accept, &mut buf)?;
            requests.push((request, report));
        }
        requests.sort();
        requests.dedup();
        Ok(Some(PreparedRedactionApply { requests }))
    }

    /// The checks of one carrier and its request (see [`Store::prepare_redaction_apply`]).
    /// Returns the report hash the apply binds.
    #[allow(clippy::too_many_arguments)]
    fn check_apply(
        &self,
        view: &str,
        included: &[Hash],
        carrier: Hash,
        r: Hash,
        open: &HashSet<(u8, Hash)>,
        accept: Option<&Change>,
        buf: &mut [u8],
    ) -> Result<Hash, StoreError> {
        // the carrier: a change of the proposing view, in its history
        if !included.contains(&carrier) || self.change(&carrier)?.view != view {
            return Err(refused(format!(
                "change {carrier} carries redaction request {r} but is not in the history of view {view:?}: a carrier lands only with a proposal of its own view"
            )));
        }
        // the request: it names the carrier, it is its own canonical record, and its batch is
        // sealed before this one
        let rloc = self
            .index()
            .typed(kinds::REDACTION, &r)?
            .ok_or(StoreError::NotFound(r))?;
        let request = self.redaction_request(&r)?;
        if rdy_model::encoding::encoded_hash(request.encoding(), &encode(&request)) != r {
            return Err(StoreError::corrupt_at(rloc));
        }
        if request.carrier != carrier {
            return Err(refused(format!(
                "redaction request {r} names carrier {}, not {carrier}",
                request.carrier
            )));
        }
        let unsealed = |kind: u8, h: &Hash| open.contains(&(kind, *h));
        let early = || {
            refused(format!(
                "redaction request {r} and its residues must be sealed before the landing that applies it"
            ))
        };
        if unsealed(kinds::REDACTION, &r) {
            return Err(early());
        }
        check_bounds(&request)?;
        let report = request
            .manifest
            .report_hash(buf)
            .map_err(|_| StoreError::RedactionLimit {
                limit: limit::RECORD,
            })?;
        // the residues the spans name: sealed, and stored before the request
        let mut stored: Vec<(Hash, RedactionResidue, u16)> = vec![];
        for span in &request.manifest.spans {
            let Some(rh) = span.residue else {
                continue;
            };
            if unsealed(kinds::REDACTION_RESIDUE, &rh) {
                return Err(early());
            }
            if stored.iter().any(|(h, _, _)| *h == rh) {
                continue;
            }
            let corrupt = || StoreError::corrupt_at(location(span.place));
            if self
                .index()
                .typed(kinds::REDACTION_RESIDUE, &rh)?
                .is_none_or(|l| l >= rloc)
            {
                return Err(corrupt());
            }
            // the residue and the encoding its frame records
            let (raw, payload) = self
                .get_kind_raw(kinds::REDACTION_RESIDUE, &rh)
                .map_err(|_| corrupt())?;
            let (residue, identity) =
                crate::codec::decode_identified::<RedactionResidue>(raw, &payload)
                    .map_err(|_| corrupt())?;
            stored.push((rh, residue, identity.version));
        }
        let residues: HashMap<Hash, (&RedactionResidue, u16)> =
            stored.iter().map(|(h, res, e)| (*h, (res, *e))).collect();
        // the frozen selection, its spans, and every physical copy, as preparation checks them
        let sel = self.check_selection(&request)?;
        let boundary = Boundary::Apply { request: rloc };
        let (listed, _) = self.check_spans(&request, &sel, &residues, boundary)?;
        self.check_coverage(&request, &sel, &listed, boundary)?;
        // the acceptance change, written in this batch, writes no selected version
        if let Some(a) = accept
            && a.ops.iter().any(|op| match op {
                Op::Create { block } | Op::Update { block, .. } => {
                    sel.versions.contains(&block.version_hash())
                }
                Op::Delete { .. } => false,
            })
        {
            return Err(StoreError::RedactionStale);
        }
        Ok(report)
    }
}
