//! A checked record source without a store (D-D2NPN: "verify-on-receive"; D-48NYM; hub
//! r-7GS51: a stream render "with no store open"). [`CheckedStream`] checks one sync batch as a
//! take checks an upload, and then answers reads from it: a render reads the tagged state of a
//! stream that no holder or project ever stored.
//!
//! The completeness and removal checks here are the take's own (`crate::take_batch` calls the
//! same functions over the holder and the incoming files): every prerequisite is held, the root
//! TAG decodes, every incoming record is in the root's closure (forward links and the closure's
//! attachments), every incoming PLAN and ANSWER keeps its typed context as fsck checks a
//! holder's ([`check_typed_context`]), every new apply passes its portable proof
//! (`sync_proof::check`), every dropped record names a validated apply that approves its exact
//! tuple, and each approved or dropped key has one tuple. [`check_complete`] runs them over any
//! [`ObjectSource`] with nothing held.
//! The take's step 7 (a present change that embeds an approved block version and that no
//! approval covers) reads only incoming records too: [`CheckedStream`] finds it with the same
//! rule as the take ([`CheckedStream::uncovered_change`]), and its caller refuses it with the
//! take's own error.
//! The receiver's own checks stay in the take: the repo and mode, the upload target, SIG's
//! subject rule over the holder, the scan of the holder's local copies, the tag collision policy
//! and the append.
//!
//! A [`CheckedStream`] holds no payload: it indexes each record's frame offset (or a dropped
//! record's descriptor), at most [`MAX_RECORDS`] descriptors, and reads a record again, with its
//! frame and hash checked, when a read needs it. While its checks run, the open keeps a bounded
//! copy of the records its later checks read again (`RecordCache`), and drops it before the
//! stream is handed out. A record that an approved removal covers reads as its dropped
//! identity, never as its bytes.
use crate::bounded;
use crate::decoded_record::DecodedRecord;
use crate::error::StoreError;
use crate::format::StoreFeatures;
use crate::kinds;
use crate::object_refs::{ObjectKey, ObjectRef};
use crate::plan::Place as PlanPlace;
use crate::segment::HEADER;
use crate::stream_error::{LIMIT_GRAPH_EDGES, LIMIT_OBJECT_RECORDS, Reason, StreamError};
use crate::sync_proof::{self, ObjectSource, PortableRemoval, RemovalObject};
use crate::sync_stream::{
    MAX_EDGES, MAX_RECORDS, StreamHeader, StreamPurpose, StreamRecord, check_batch_with,
};
use crate::take_batch::UploadFacts;
use rdy_model::redaction::{Redaction, RedactionApply, RedactionResidue};
use rdy_model::signature::Signature;
use rdy_model::{Answer, Block, BlockId, Hash, LandingRecord, StateSnapshot, Tag};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

/// The most records the record cache of one open keeps (`RecordCache`).
pub const OPEN_CACHE_ENTRIES: usize = 4096;

/// The most accounted bytes the record cache of one open keeps (`RecordCache`): each kept
/// record's payload, its decoded value's charge (`value_charge`) once it is kept, and
/// [`OPEN_CACHE_ENTRY_BYTES`].
pub const OPEN_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// The bytes one kept record is accounted beyond its payload: its key, its slot and its
/// buffer's header.
pub const OPEN_CACHE_ENTRY_BYTES: usize = 96;

/// The kinds whose records a later check of the same open reads again, so the record cache
/// keeps them: the attachments, which the closure walk links and decodes and the delta,
/// typed-context, apply and relay checks decode again, and the changes and landings, which the
/// closure walk links and the take's step 7 and the typed context read again.
const CACHED_KINDS: &[u8] = &[
    kinds::TAG,
    kinds::ANSWER,
    kinds::SIGNATURE,
    kinds::REDACTION,
    kinds::REDACTION_APPLY,
    kinds::REDACTION_RESIDUE,
    kinds::PLAN,
    kinds::DISPUTE,
    kinds::DISPUTE_RESOLUTION,
    kinds::CHECK_REQUEST,
    kinds::REVIEW,
    kinds::SNAPSHOT_DELTA,
    kinds::CHANGE,
    kinds::LANDING,
];

/// The checks of one open, in their order: what a record read is counted under
/// ([`OpenCounts`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The batch check (`check_batch_with`): framing, hashes, each record's one bounded decode.
    Batch,
    Prerequisites,
    Root,
    Closure,
    Deltas,
    Context,
    Applies,
    Drops,
    Relay,
    Uncovered,
    Mask,
    /// Reads of an opened stream (its cache dropped).
    Opened,
}

/// Tests only: the record reads and typed decodes of the opens on this thread, by check.
/// `reads` are the frames read again from the input (each one sought, read and hashed), `hits`
/// the reads the record cache of the open answered. `decodes` are the bounded typed decodes
/// (`crate::bounded::decode` and `crate::plan_record::decode_body`, each one parse of record
/// bytes into a value), `decoded_hits` the typed reads a value the cache kept answered with no
/// decode. A frame read and a decode are counted apart: a hit on a kept payload still decodes
/// it when its value was not kept. `kept_entries` and `kept_bytes` are the most any one open's
/// cache held, its payloads and its values together.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenCounts {
    pub prerequisite_reads: u64,
    pub root_reads: u64,
    pub closure_reads: u64,
    pub delta_reads: u64,
    pub context_reads: u64,
    pub apply_reads: u64,
    pub drop_reads: u64,
    pub relay_reads: u64,
    pub uncovered_reads: u64,
    pub mask_reads: u64,
    pub opened_reads: u64,
    pub hits: u64,
    pub batch_decodes: u64,
    pub prerequisite_decodes: u64,
    pub root_decodes: u64,
    pub closure_decodes: u64,
    pub delta_decodes: u64,
    pub context_decodes: u64,
    pub apply_decodes: u64,
    pub drop_decodes: u64,
    pub relay_decodes: u64,
    pub uncovered_decodes: u64,
    pub mask_decodes: u64,
    pub decoded_hits: u64,
    pub kept_entries: u64,
    pub kept_bytes: u64,
}

impl OpenCounts {
    /// The frames read again while the stream was checked (every check of the open).
    pub fn open_reads(&self) -> u64 {
        self.prerequisite_reads
            + self.root_reads
            + self.closure_reads
            + self.delta_reads
            + self.context_reads
            + self.apply_reads
            + self.drop_reads
            + self.relay_reads
            + self.uncovered_reads
            + self.mask_reads
    }

    /// The typed decodes the checks after the batch check made (every check of the open but
    /// the batch check's one decode of each record).
    pub fn check_decodes(&self) -> u64 {
        self.prerequisite_decodes
            + self.root_decodes
            + self.closure_decodes
            + self.delta_decodes
            + self.context_decodes
            + self.apply_decodes
            + self.drop_decodes
            + self.relay_decodes
            + self.uncovered_decodes
            + self.mask_decodes
    }
}

thread_local! {
    static PHASE: Cell<Phase> = const { Cell::new(Phase::Opened) };
    static OPEN_COUNTS: Cell<OpenCounts> = Cell::new(OpenCounts::default());
    static CACHE_CAPS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    /// This thread's typed decodes when the current check began.
    static DECODE_MARK: Cell<u64> = const { Cell::new(0) };
}

/// This thread's typed decodes so far: the bounded decoder's and the plan decoder's.
fn decodes_now() -> u64 {
    bounded::decodes_for_tests().wrapping_add(crate::plan_record::counts_for_tests().decodes)
}

/// Notes that the checks of an open move on to `p`: the typed decodes since the current check
/// began are counted under it (none outside an open's checks).
fn phase(p: Phase) {
    let now = decodes_now();
    let last = DECODE_MARK.with(|c| c.replace(now));
    let made = if now >= last { now - last } else { now };
    let at = PHASE.with(|c| c.replace(p));
    if made > 0 {
        count(|n| {
            let field = match at {
                Phase::Batch => &mut n.batch_decodes,
                Phase::Prerequisites => &mut n.prerequisite_decodes,
                Phase::Root => &mut n.root_decodes,
                Phase::Closure => &mut n.closure_decodes,
                Phase::Deltas => &mut n.delta_decodes,
                Phase::Context => &mut n.context_decodes,
                Phase::Applies => &mut n.apply_decodes,
                Phase::Drops => &mut n.drop_decodes,
                Phase::Relay => &mut n.relay_decodes,
                Phase::Uncovered => &mut n.uncovered_decodes,
                Phase::Mask => &mut n.mask_decodes,
                Phase::Opened => return,
            };
            *field += made;
        });
    }
}

/// Counts with `f` on this thread's [`OpenCounts`].
fn count(f: impl FnOnce(&mut OpenCounts)) {
    OPEN_COUNTS.with(|c| {
        let mut n = c.get();
        f(&mut n);
        c.set(n);
    });
}

/// Counts one frame read again from the input, under the check reading it.
fn count_read() {
    let p = PHASE.with(Cell::get);
    count(|n| {
        let at = match p {
            Phase::Batch => return,
            Phase::Prerequisites => &mut n.prerequisite_reads,
            Phase::Root => &mut n.root_reads,
            Phase::Closure => &mut n.closure_reads,
            Phase::Deltas => &mut n.delta_reads,
            Phase::Context => &mut n.context_reads,
            Phase::Applies => &mut n.apply_reads,
            Phase::Drops => &mut n.drop_reads,
            Phase::Relay => &mut n.relay_reads,
            Phase::Uncovered => &mut n.uncovered_reads,
            Phase::Mask => &mut n.mask_reads,
            Phase::Opened => &mut n.opened_reads,
        };
        *at += 1;
    });
}

/// Tests only: this thread's [`OpenCounts`] since the last call, which starts them again.
#[doc(hidden)]
pub fn take_open_counts_for_tests() -> OpenCounts {
    OPEN_COUNTS.with(|c| c.replace(OpenCounts::default()))
}

/// Tests only: the record cache of each open on this thread keeps at most `entries` records and
/// `bytes` accounted bytes until the guard drops; `(0, 0)` keeps none, every read going to the
/// input as it did before the cache.
#[doc(hidden)]
pub fn open_cache_caps_for_tests(entries: usize, bytes: usize) -> OpenCacheCaps {
    OpenCacheCaps(CACHE_CAPS.with(|c| c.replace(Some((entries, bytes)))))
}

/// Restores the caps [`open_cache_caps_for_tests`] replaced when dropped.
#[doc(hidden)]
#[must_use = "the caps hold only while the guard lives"]
pub struct OpenCacheCaps(Option<(usize, usize)>);

impl std::ops::Drop for OpenCacheCaps {
    fn drop(&mut self) {
        CACHE_CAPS.with(|c| c.set(self.0));
    }
}

/// The present records one open read and checked, kept for the later checks of the same open
/// (the closure walk links each record; the delta, typed-context, apply, relay and step 7
/// checks read some of them again). Only the [`CACHED_KINDS`] are kept, at most
/// [`OPEN_CACHE_ENTRIES`] records and [`OPEN_CACHE_BYTES`] accounted bytes; a record that
/// does not fit is not kept, and nothing is evicted. A kept payload is the one the frame read
/// gave, its hash checked, so a hit answers what a read again would; a miss reads the frame.
///
/// A kept record also keeps its decoded value once a check decodes it
/// ([`DecodedRecord::decode`], the batch check's own decoder), charged by its retained
/// allocation (`value_charge`) within the same byte cap; a value that does not fit is not
/// kept. A later check of the same open reads the kept value instead of decoding the payload
/// again; with no kept value it decodes as it did before.
///
/// The cache belongs to one [`Indexed`] for the checks of its open only, and is dropped
/// before the stream is handed out: no read after the checks, and no other stream or source,
/// is answered from it.
struct RecordCache {
    kept: HashMap<ObjectKey, Kept>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

/// One record the open's cache keeps: its encoding and payload, and its decoded value once a
/// check decoded it.
struct Kept {
    encoding: u16,
    payload: Vec<u8>,
    value: Option<Arc<DecodedRecord>>,
}

impl RecordCache {
    fn new() -> RecordCache {
        let (max_entries, max_bytes) = CACHE_CAPS
            .with(Cell::get)
            .unwrap_or((OPEN_CACHE_ENTRIES, OPEN_CACHE_BYTES));
        RecordCache {
            kept: HashMap::new(),
            bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    /// Keeps `payload` of `key` when its kind is kept and it fits.
    fn keep(&mut self, key: ObjectKey, encoding: u16, payload: &[u8]) {
        if !CACHED_KINDS.contains(&key.kind) || self.kept.contains_key(&key) {
            return;
        }
        let size = payload.len().saturating_add(OPEN_CACHE_ENTRY_BYTES);
        if self.kept.len() >= self.max_entries || size > self.max_bytes - self.bytes {
            return;
        }
        self.kept.insert(
            key,
            Kept {
                encoding,
                payload: payload.to_vec(),
                value: None,
            },
        );
        self.bytes += size;
        self.counted();
    }

    /// Keeps `value`, the decoded value of the kept record `key`, when its charge fits.
    fn keep_value(&mut self, key: &ObjectKey, value: &Arc<DecodedRecord>) {
        let Some(k) = self.kept.get_mut(key) else {
            return;
        };
        if k.value.is_some() {
            return;
        }
        let Some(size) = value_charge(value) else {
            return;
        };
        if size > self.max_bytes - self.bytes {
            return;
        }
        k.value = Some(Arc::clone(value));
        self.bytes += size;
        self.counted();
    }

    /// Notes the most this cache has held.
    fn counted(&self) {
        let (entries, bytes) = (self.kept.len() as u64, self.bytes as u64);
        count(|n| {
            n.kept_entries = n.kept_entries.max(entries);
            n.kept_bytes = n.kept_bytes.max(bytes);
        });
    }
}

/// The bytes a kept decoded value is charged: a conservative estimate of the allocation it
/// retains while kept, the shared allocation that holds the record (its counts and the
/// [`DecodedRecord`]), the boxed value's inline size, and its nested storage
/// ([`Charge`]). None for a value the cache does not keep (a kind outside [`CACHED_KINDS`]).
fn value_charge(d: &DecodedRecord) -> Option<usize> {
    fn walk<T: serde::Serialize>(v: &T) -> Option<usize> {
        let mut c = Charge { bytes: 0 };
        serde::Serialize::serialize(v, &mut c).ok()?;
        Some(
            c.bytes
                .saturating_add(std::mem::size_of::<T>())
                .saturating_add(std::mem::size_of::<DecodedRecord>())
                .saturating_add(2 * CHARGE_ALLOCATION),
        )
    }
    use crate::plan_record::PlanRecord;
    match d {
        DecodedRecord::Tag(v) => walk(&**v),
        DecodedRecord::Answer(v) => walk(&**v),
        DecodedRecord::Signature(v) => walk(&**v),
        DecodedRecord::Redaction(v) => walk(&**v),
        DecodedRecord::RedactionApply(v) => walk(&**v),
        DecodedRecord::RedactionResidue(v) => walk(&**v),
        DecodedRecord::Plan(v) => match &**v {
            // the record's own enum around its version or delta
            PlanRecord::Full(p) => walk(p),
            PlanRecord::Delta(p) => walk(p),
        }
        .map(|n| n.saturating_add(std::mem::size_of::<PlanRecord>())),
        DecodedRecord::Dispute(v) => walk(&**v),
        DecodedRecord::DisputeResolution(v) => walk(&**v),
        DecodedRecord::CheckRequest(v) => walk(&**v),
        DecodedRecord::Review(v) => walk(&**v),
        DecodedRecord::SnapshotDelta(v) => walk(&**v),
        DecodedRecord::Change(v) => walk(&**v),
        DecodedRecord::Landing(v) => walk(&**v),
        _ => None,
    }
}

/// The charge of one heap allocation beyond its contents: the allocator's header and rounding.
const CHARGE_ALLOCATION: usize = 16;

/// The charge of one element of a sequence or map, as a multiple of its inline size: a vector
/// that grew by doubling holds up to twice its elements, and a B-tree node at its least
/// occupancy holds a little over twice its entries' size, with its child pointers on top.
const CHARGE_ELEMENT: usize = 3;

/// A walk of a decoded value through its own `Serialize` that adds up the storage it owns
/// beyond its inline size: each string or byte string its length and an allocation, each
/// sequence or map an allocation and [`CHARGE_ELEMENT`] times each element's or entry's inline
/// size. Struct fields, tuple items, options, newtypes and enum payloads are inline in what
/// holds them and add only their own nested storage; scalars add nothing. The rdy model's
/// stored types own their storage through these alone (no boxed or shared field), and a field
/// a type does not serialize (a read identity) holds no allocation, so the walk misses no
/// storage. It writes nothing.
struct Charge {
    bytes: usize,
}

/// A [`Charge`] walk never fails; this is the error type `Serialize` asks for.
#[derive(Debug)]
struct ChargeError;

impl std::fmt::Display for ChargeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("charge walk failed")
    }
}

impl std::error::Error for ChargeError {}

impl serde::ser::Error for ChargeError {
    fn custom<T: std::fmt::Display>(_: T) -> Self {
        ChargeError
    }
}

impl Charge {
    fn add(&mut self, n: usize) {
        self.bytes = self.bytes.saturating_add(n);
    }

    /// One element or entry part of inline type `T`, then its own storage.
    fn element<T: serde::Serialize + ?Sized>(&mut self, v: &T) -> Result<(), ChargeError> {
        self.add(CHARGE_ELEMENT.saturating_mul(std::mem::size_of_val(v)));
        v.serialize(self)
    }
}

impl serde::Serializer for &mut Charge {
    type Ok = ();
    type Error = ChargeError;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    fn is_human_readable(&self) -> bool {
        false
    }
    fn serialize_bool(self, _: bool) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_i8(self, _: i8) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_i16(self, _: i16) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_i32(self, _: i32) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_i64(self, _: i64) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_u8(self, _: u8) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_u16(self, _: u16) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_u32(self, _: u32) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_u64(self, _: u64) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_f32(self, _: f32) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_f64(self, _: f64) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_char(self, _: char) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_str(self, v: &str) -> Result<(), ChargeError> {
        self.add(v.len().saturating_add(CHARGE_ALLOCATION));
        Ok(())
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<(), ChargeError> {
        self.add(v.len().saturating_add(CHARGE_ALLOCATION));
        Ok(())
    }
    fn serialize_none(self) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_some<T: serde::Serialize + ?Sized>(self, v: &T) -> Result<(), ChargeError> {
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<(), ChargeError> {
        Ok(())
    }
    fn serialize_newtype_struct<T: serde::Serialize + ?Sized>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<(), ChargeError> {
        v.serialize(self)
    }
    fn serialize_newtype_variant<T: serde::Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        v: &T,
    ) -> Result<(), ChargeError> {
        v.serialize(self)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self, ChargeError> {
        self.add(CHARGE_ALLOCATION);
        Ok(self)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self, ChargeError> {
        Ok(self)
    }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self, ChargeError> {
        Ok(self)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self, ChargeError> {
        Ok(self)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self, ChargeError> {
        self.add(CHARGE_ALLOCATION);
        Ok(self)
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self, ChargeError> {
        Ok(self)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self, ChargeError> {
        Ok(self)
    }
}

impl serde::ser::SerializeSeq for &mut Charge {
    type Ok = ();
    type Error = ChargeError;
    fn serialize_element<T: serde::Serialize + ?Sized>(
        &mut self,
        v: &T,
    ) -> Result<(), ChargeError> {
        self.element(v)
    }
    fn end(self) -> Result<(), ChargeError> {
        Ok(())
    }
}

impl serde::ser::SerializeMap for &mut Charge {
    type Ok = ();
    type Error = ChargeError;
    fn serialize_key<T: serde::Serialize + ?Sized>(&mut self, v: &T) -> Result<(), ChargeError> {
        self.element(v)
    }
    fn serialize_value<T: serde::Serialize + ?Sized>(&mut self, v: &T) -> Result<(), ChargeError> {
        self.element(v)
    }
    fn end(self) -> Result<(), ChargeError> {
        Ok(())
    }
}

impl serde::ser::SerializeTuple for &mut Charge {
    type Ok = ();
    type Error = ChargeError;
    fn serialize_element<T: serde::Serialize + ?Sized>(
        &mut self,
        v: &T,
    ) -> Result<(), ChargeError> {
        v.serialize(&mut **self)
    }
    fn end(self) -> Result<(), ChargeError> {
        Ok(())
    }
}

impl serde::ser::SerializeTupleStruct for &mut Charge {
    type Ok = ();
    type Error = ChargeError;
    fn serialize_field<T: serde::Serialize + ?Sized>(&mut self, v: &T) -> Result<(), ChargeError> {
        v.serialize(&mut **self)
    }
    fn end(self) -> Result<(), ChargeError> {
        Ok(())
    }
}

impl serde::ser::SerializeTupleVariant for &mut Charge {
    type Ok = ();
    type Error = ChargeError;
    fn serialize_field<T: serde::Serialize + ?Sized>(&mut self, v: &T) -> Result<(), ChargeError> {
        v.serialize(&mut **self)
    }
    fn end(self) -> Result<(), ChargeError> {
        Ok(())
    }
}

impl serde::ser::SerializeStruct for &mut Charge {
    type Ok = ();
    type Error = ChargeError;
    fn serialize_field<T: serde::Serialize + ?Sized>(
        &mut self,
        _: &'static str,
        v: &T,
    ) -> Result<(), ChargeError> {
        v.serialize(&mut **self)
    }
    fn end(self) -> Result<(), ChargeError> {
        Ok(())
    }
}

impl serde::ser::SerializeStructVariant for &mut Charge {
    type Ok = ();
    type Error = ChargeError;
    fn serialize_field<T: serde::Serialize + ?Sized>(
        &mut self,
        _: &'static str,
        v: &T,
    ) -> Result<(), ChargeError> {
        v.serialize(&mut **self)
    }
    fn end(self) -> Result<(), ChargeError> {
        Ok(())
    }
}

/// The refusal of a prerequisite that neither the incoming records nor the receiver holds.
pub(crate) fn missing(key: ObjectKey) -> StreamError {
    StreamError {
        code: "E_UNRESOLVED_REF",
        message: format!("stream prerequisite {key} is missing"),
        fix: "send the missing object with its dependencies".into(),
        record: Some(0),
        offset: 0,
        object: Some(key),
    }
}

/// E_BAD_RECORD `reason`, naming `object`.
pub(crate) fn bad(reason: Reason, object: ObjectKey) -> StreamError {
    StreamError::bad_record(0, 0, reason).with_object(Some(object))
}

/// A dropped record's descriptor: the encoding of the removed frame, its original length, the
/// apply that removed it and its residue (none for a blob chunk).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Drop {
    pub(crate) encoding: u16,
    pub(crate) original_len: u32,
    pub(crate) apply: Hash,
    pub(crate) residue: Option<Hash>,
}

/// How the shared checks look records up: through a record source, with cheaper answers where
/// the source keeps an index (a take's union, a checked stream). Each answer is what
/// [`ObjectSource::record`] would give.
pub(crate) trait Records {
    /// The source the proofs and typed reads go through.
    fn object_source(&mut self) -> &mut dyn ObjectSource;
    /// Whether the source holds a record of `key`, present or dropped.
    fn has(&mut self, key: &ObjectKey) -> Result<bool, StreamError>;
    /// The forward links of `key`'s records: a present record's references (a kind-None link as
    /// it is written), then each dropped representation's residue and apply. None when the
    /// source does not hold `key`.
    fn links(&mut self, key: ObjectKey) -> Result<Option<Vec<ObjectRef>>, StreamError>;
    /// The record number and frame offset of `key`'s present record in the incoming files, when
    /// the source indexes them; a refusal names them.
    fn position(&self, _key: &ObjectKey) -> Option<(u64, u64)> {
        None
    }
    /// Whether the source indexes `key` in memory, so its links cost no read of a holder: true
    /// for every key of a source with no holder. The closure walk expands these keys first.
    fn in_memory(&self, _key: &ObjectKey) -> bool {
        true
    }
    /// The decoded value of `key`'s present record, when the source keeps decoded values for
    /// its checks (a checked stream's open): what [`DecodedRecord::decode`] of the record gives,
    /// decoded at most once. None when it keeps none: the caller reads and decodes the record.
    fn value(&mut self, _key: &ObjectKey) -> Result<Option<Arc<DecodedRecord>>, StreamError> {
        Ok(None)
    }
    /// [`Records::value`] only when the value is kept already: no read and no decode.
    fn kept(&self, _key: &ObjectKey) -> Option<Arc<DecodedRecord>> {
        None
    }
    /// The delta the holder holds for `landing`; None for a source with no holder.
    fn held_delta_of(&mut self, _landing: &Hash) -> Result<Option<Hash>, StreamError> {
        Ok(None)
    }
    /// The keys of the holder's records of the [`ATTACHING_KINDS`] that are not incoming, when
    /// the holder's history is incomplete (D-4PV25): a canon state's attachments of its root
    /// (the root's sealed plan, its tags, answers, signatures and carried shapes) are held, and
    /// their frontier edges lead into the incoming history, so the closure walk attaches them
    /// as it attaches incoming ones. Empty for a source with no holder, and for a holder with
    /// its whole history, which holds the closure of every record it holds.
    fn held_attachments(&mut self) -> Result<Vec<ObjectKey>, StreamError> {
        Ok(Vec::new())
    }
}

/// The forward links of one record, under the features of the stream or store that holds it:
/// its references, then its removal proof.
pub(crate) fn record_links(
    key: ObjectKey,
    record: &StreamRecord,
    features: &StoreFeatures,
) -> Result<Vec<ObjectRef>, StreamError> {
    let mut links = record
        .refs(features)
        .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(key)))?;
    links.extend(record.proof().map(|k| ObjectRef {
        kind: Some(k.kind),
        hash: k.hash,
    }));
    Ok(links)
}

/// Any record source, every answer read through [`ObjectSource::record`], its links under the
/// features its headers declare.
struct Plain<'a>(&'a mut dyn ObjectSource, StoreFeatures);

impl Records for Plain<'_> {
    fn object_source(&mut self) -> &mut dyn ObjectSource {
        &mut *self.0
    }

    fn has(&mut self, key: &ObjectKey) -> Result<bool, StreamError> {
        Ok(self.0.record(*key)?.is_some())
    }

    fn links(&mut self, key: ObjectKey) -> Result<Option<Vec<ObjectRef>>, StreamError> {
        match self.0.record(key)? {
            Some(r) => record_links(key, &r, &self.1).map(Some),
            None => Ok(None),
        }
    }
}

/// The record `key`, decoded within its bounds; None when the source does not hold it present.
pub(crate) fn typed<T: serde::de::DeserializeOwned + 'static>(
    source: &mut dyn ObjectSource,
    key: ObjectKey,
) -> Result<Option<T>, StreamError> {
    match source.record(key)?.as_ref().and_then(StreamRecord::typed) {
        Some(r) => r
            .map(Some)
            .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(key))),
        None => Ok(None),
    }
}

/// [`typed`] through `rec`'s decoded values ([`Records::value`]): a value of type `T` is the
/// one [`typed`] would decode (`DecodedRecord::value`), so it answers with no decode; with none,
/// or one of another type, the record is read and decoded by [`typed`].
fn typed_rec<T: serde::de::DeserializeOwned + Clone + 'static>(
    rec: &mut dyn Records,
    key: ObjectKey,
) -> Result<Option<T>, StreamError> {
    if let Some(d) = rec.value(&key)?
        && let Some(v) = d.value::<T>()
    {
        return Ok(Some(v.clone()));
    }
    typed(rec.object_source(), key)
}

/// The seal of the PLAN record `key` of `rec`, from its own frame (a whole version or a
/// delta): None when it is absent, removed or seals nothing.
fn plan_seal_of(
    rec: &mut dyn Records,
    key: ObjectKey,
) -> Result<Option<rdy_model::plan::PlanSeal>, StreamError> {
    if let Some(d) = rec.value(&key)?
        && let Some(r) = d.value::<crate::plan_record::PlanRecord>()
    {
        return Ok(r.seal().cloned());
    }
    let source = rec.object_source();
    let Some(StreamRecord::Present {
        key,
        encoding,
        payload,
        ..
    }) = source.record(key)?
    else {
        return Ok(None);
    };
    let raw = crate::codec::raw_kind(key.kind, encoding);
    match crate::plan_record::decode(raw, &payload) {
        Ok((r, _)) => Ok(r.seal().cloned()),
        Err(e) => Err(StreamError::from_record(0, 0, &e).with_object(Some(key))),
    }
}

/// Checks that every prerequisite is a record of the source: the first missing one, in key
/// order, is E_UNRESOLVED_REF.
pub(crate) fn check_prerequisites(
    rec: &mut dyn Records,
    prerequisites: &BTreeSet<ObjectKey>,
) -> Result<(), StreamError> {
    for p in prerequisites {
        if !rec.has(p)? {
            return Err(missing(*p));
        }
    }
    Ok(())
}

/// The root TAG `root_key`, decoded; a source without it is E_UNRESOLVED_REF.
pub(crate) fn root_tag(rec: &mut dyn Records, root_key: ObjectKey) -> Result<Tag, StreamError> {
    typed_rec(rec, root_key)?.ok_or_else(|| missing(root_key))
}

/// The key a link names: its own kind, or for a kind-None link the one record of the source of
/// its hash (none: kind 0; two or more: `ambiguous object kind`).
pub(crate) fn resolve(
    rec: &mut dyn Records,
    from: ObjectKey,
    r: ObjectRef,
) -> Result<ObjectKey, StreamError> {
    if let Some(kind) = r.kind {
        return Ok(ObjectKey { kind, hash: r.hash });
    }
    let mut found = None;
    for &kind in crate::sync_stream::sync_kinds() {
        let k = ObjectKey { kind, hash: r.hash };
        if rec.has(&k)? {
            if found.is_some() {
                return Err(bad(Reason::AmbiguousObjectKind, from));
            }
            found = Some(k);
        }
    }
    Ok(found.unwrap_or(ObjectKey {
        kind: 0,
        hash: r.hash,
    }))
}

/// The reverse attachments of the incoming records, by what triggers them.
#[derive(Default)]
struct Attachments {
    /// Answers by each hash they target.
    answers: HashMap<Hash, Vec<ObjectKey>>,
    /// Signatures by subject.
    signatures: HashMap<Hash, Vec<ObjectKey>>,
    /// Requests by carrier.
    requests: HashMap<Hash, Vec<ObjectKey>>,
    /// Applies by each object their request names.
    applies: HashMap<ObjectKey, Vec<ObjectKey>>,
    /// Sealed plans by the landing their seal names.
    seals: HashMap<Hash, Vec<ObjectKey>>,
    /// The relay answers of the root (O11).
    relay: Vec<ObjectKey>,
    /// Disputes by the landing they dispute.
    disputes: HashMap<Hash, Vec<ObjectKey>>,
    /// Dispute resolutions by the dispute they resolve.
    resolutions: HashMap<Hash, Vec<ObjectKey>>,
    /// Check requests by the change and the proposal version their subject names.
    checks: HashMap<ObjectKey, Vec<ObjectKey>>,
    /// Check reviews by the request they answer.
    verdicts: HashMap<Hash, Vec<ObjectKey>>,
    /// Snapshot deltas by the landing they record (D-7K4Z0).
    deltas: HashMap<Hash, Vec<ObjectKey>>,
    /// Tags by the landing they name: a canon history's attachments (D-KE83X).
    tags: HashMap<Hash, Vec<ObjectKey>>,
}

/// The kinds whose records a closure walk attaches by what they name, not by a link to them: a
/// canon history attaches its TAGs this way as well.
pub(crate) const ATTACHING_KINDS: &[u8] = &[
    kinds::TAG,
    kinds::ANSWER,
    kinds::SIGNATURE,
    kinds::REDACTION,
    kinds::REDACTION_APPLY,
    kinds::PLAN,
    kinds::DISPUTE,
    kinds::DISPUTE_RESOLUTION,
    kinds::CHECK_REQUEST,
    kinds::REVIEW,
    kinds::SNAPSHOT_DELTA,
];

/// Collects the attachments of the records `keys` (the incoming ones, and a partial holder's
/// [`Records::held_attachments`]): every answer, signature, request and apply they hold. The
/// root's relay answer is one that targets exactly the root TAG (`is_relay_answer_of`): an
/// answer to a tag of the same name that targets another tag object is not attached by name.
fn attachments<'k>(
    source: &mut dyn Records,
    root_key: ObjectKey,
    root: Option<&Tag>,
    keys: impl Iterator<Item = &'k ObjectKey>,
) -> Result<Attachments, StreamError> {
    let mut a = Attachments::default();
    let canon = root_key.kind == kinds::LANDING;
    let keys =
        keys.filter(|k| (canon || k.kind != kinds::TAG) && ATTACHING_KINDS.contains(&k.kind));
    for k in keys.copied() {
        match k.kind {
            kinds::ANSWER => {
                let Some(answer) = typed_rec::<Answer>(source, k)? else {
                    continue;
                };
                for t in &answer.targets {
                    a.answers.entry(*t).or_default().push(k);
                }
                if let Some(root) = root
                    && crate::holder::is_relay_answer_of(&answer, &root_key.hash, &root.name)
                {
                    a.relay.push(k);
                }
            }
            kinds::SIGNATURE => {
                if let Some(g) = typed_rec::<Signature>(source, k)? {
                    a.signatures.entry(g.subject).or_default().push(k);
                }
            }
            kinds::REDACTION => {
                if let Some(r) = typed_rec::<Redaction>(source, k)? {
                    a.requests.entry(r.carrier).or_default().push(k);
                }
            }
            kinds::PLAN => {
                // a whole version or a delta: both hold their seal whole
                if let Some(seal) = plan_seal_of(source, k)? {
                    a.seals.entry(seal.landing).or_default().push(k);
                }
            }
            kinds::DISPUTE => {
                if let Some(d) = typed_rec::<rdy_model::dispute::Dispute>(source, k)? {
                    a.disputes.entry(d.landing).or_default().push(k);
                }
            }
            kinds::DISPUTE_RESOLUTION => {
                if let Some(r) = typed_rec::<rdy_model::dispute::DisputeResolution>(source, k)? {
                    a.resolutions.entry(r.dispute).or_default().push(k);
                }
            }
            kinds::CHECK_REQUEST => {
                if let Some(r) = typed_rec::<rdy_model::check_request::CheckRequest>(source, k)? {
                    for (kind, h) in [
                        (kinds::CHANGE, r.subject.change),
                        (kinds::PROPOSAL, r.subject.version),
                    ] {
                        if let Some(hash) = h {
                            a.checks
                                .entry(ObjectKey { kind, hash })
                                .or_default()
                                .push(k);
                        }
                    }
                }
            }
            kinds::SNAPSHOT_DELTA => {
                if let Some(d) = typed_rec::<rdy_model::SnapshotDelta>(source, k)? {
                    a.deltas.entry(d.landing).or_default().push(k);
                }
            }
            kinds::TAG => {
                if let Some(t) = typed_rec::<Tag>(source, k)? {
                    a.tags.entry(t.landing).or_default().push(k);
                }
            }
            kinds::REVIEW => {
                if let Some(rdy_model::ReviewSubject::Check { request }) =
                    typed::<rdy_model::Review>(source.object_source(), k)?.map(|r| r.subject)
                {
                    a.verdicts.entry(request).or_default().push(k);
                }
            }
            _ => {
                let Some(apply) = typed_rec::<RedactionApply>(source, k)? else {
                    continue;
                };
                let request = ObjectKey {
                    kind: kinds::REDACTION,
                    hash: apply.request,
                };
                if let Some(r) = typed_rec::<Redaction>(source, request)? {
                    for named in named_objects(&r) {
                        a.applies.entry(named).or_default().push(k);
                    }
                }
            }
        }
    }
    Ok(a)
}

/// The objects a request names, as the index's request entry names them: its spans' objects,
/// its versions and its blobs.
pub(crate) fn named_objects(r: &Redaction) -> BTreeSet<ObjectKey> {
    let m = &r.manifest;
    m.spans
        .iter()
        .map(|s| ObjectKey {
            kind: s.kind,
            hash: s.hash,
        })
        .chain(m.versions.iter().map(|(_, v)| ObjectKey {
            kind: kinds::BLOCK,
            hash: *v,
        }))
        .chain(m.blobs.iter().map(|b| ObjectKey {
            kind: kinds::BLOB_MANIFEST,
            hash: *b,
        }))
        .collect()
}

/// Under a stream that declares `snapshot_delta` (`features`), checks the deltas of the whole
/// upload (`keys`, every file's incoming keys): each incoming landing has exactly one delta,
/// incoming or the holder's, and an incoming delta of a landing the holder holds with another
/// delta is refused (`landing {l}: expected exactly one snapshot delta`). The closure walk may
/// end early; this check does not. The chains themselves are the publication check's
/// (`crate::snapshot::check_snapshot_chains`). Without the feature it checks nothing.
pub(crate) fn check_snapshot_deltas(
    rec: &mut dyn Records,
    features: &StoreFeatures,
    keys: &[ObjectKey],
) -> Result<(), StreamError> {
    if !features.has(crate::format::FEATURE_SNAPSHOT_DELTA) {
        return Ok(());
    }
    let refused = |landing: Hash| {
        crate::snapshot::stream_refusal(crate::snapshot::FoldRefusal::MissingDelta { landing })
    };
    let incoming = crate::snapshot::associate_deltas(keys, |k| typed_rec(&mut *rec, k))?;
    for (landing, delta) in &incoming {
        if let Some(held) = rec.held_delta_of(landing)?
            && held != *delta
        {
            return Err(refused(*landing));
        }
    }
    for k in keys.iter().filter(|k| k.kind == kinds::LANDING) {
        if !incoming.contains_key(&k.hash) && rec.held_delta_of(&k.hash)?.is_none() {
            return Err(refused(k.hash));
        }
    }
    Ok(())
}

/// Checks that every incoming key is in the root's closure (D-BPYN8: "a take adds a stream's
/// closure and its tag in one batch"; the take's step 5): reached from the root by forward
/// links (through every record of the source), or attached as the closure attaches it
/// (`crate::closure`): answers of reached landings and tags, signatures of reached landings and
/// of the root, the root's relay answer (O11), the sealed plans and snapshot deltas of reached
/// landings, requests of
/// reached carriers, applies whose request names a reached object, the disputes of reached
/// landings and the resolutions of reached disputes, and the check requests of reached changes
/// and proposal versions and the reviews of reached requests. The first incoming key outside it, in key order, is
/// `object is outside the tag closure`. A record of the source that is not incoming (a holder's)
/// may be reached, and is never required to be. A holder whose history is incomplete attaches
/// its own records as well ([`Records::held_attachments`]): its canon state's sealed plan and
/// the root's other attachments are held, and the older history they link to is incoming.
///
/// The walk expands the keys the source indexes in memory (`Records::in_memory`: a take's
/// union) before keys only a holder holds, and it ends once every incoming key is reached and
/// no in-memory key is left to expand. The answer is the same as a whole walk's: the walk only
/// stops once it is yes. While an incoming key is not reached, the walk goes on through the
/// holder as far as the closure goes, so an attachment of an old held landing is still found.
/// The bounds ([`MAX_RECORDS`] reached records, [`MAX_EDGES`] edges; p-VCW8D bounds what one
/// batch and one upload hold) count only what the walk visits, so held history the walk does
/// not need is never charged to them; a walk that must go through the holder is charged
/// everything it visits, as a whole walk is.
///
/// A canon or view history (D-KE83X) walks the same way from its root LANDING or VIEW_OP, with no
/// relay answer (`root` is None). A canon history also attaches each incoming TAG that names a
/// reached landing, and the signatures of reached tags. A key outside its closure is `object is
/// outside the sync closure`.
pub(crate) fn check_closure(
    rec: &mut dyn Records,
    root_key: ObjectKey,
    root: Option<&Tag>,
    input_keys: &[ObjectKey],
) -> Result<(), StreamError> {
    walk_closure(rec, root_key, root, input_keys, MAX_RECORDS, MAX_EDGES)
}

/// [`check_closure`] with its record and edge bounds named, so a test can use small ones.
fn walk_closure(
    rec: &mut dyn Records,
    root_key: ObjectKey,
    root: Option<&Tag>,
    input_keys: &[ObjectKey],
    max_records: u64,
    max_edges: u64,
) -> Result<(), StreamError> {
    let held = rec.held_attachments()?;
    let att = attachments(&mut *rec, root_key, root, input_keys.iter().chain(&held))?;
    let mut walk = Walk {
        reached: HashSet::new(),
        wanted: HashSet::new(),
        front: Vec::new(),
        back: Vec::new(),
        max_records,
    };
    walk.wanted
        .try_reserve(input_keys.len())
        .map_err(|_| StreamError::allocation(None, 0))?;
    walk.wanted.extend(input_keys.iter().copied());
    let mut edges = 0u64;
    walk.reach(&*rec, root_key)?;
    for r in &att.relay {
        walk.reach(&*rec, *r)?;
    }
    loop {
        let k = match walk.front.pop() {
            Some(k) => k,
            // every incoming key is reached: the held history left is not needed
            None if walk.wanted.is_empty() => return Ok(()),
            None => match walk.back.pop() {
                Some(k) => k,
                None => break,
            },
        };
        // forward links
        let mut links: Vec<ObjectKey> = Vec::new();
        if let Some(refs) = rec.links(k)? {
            for r in refs {
                links.push(resolve(rec, k, r)?);
            }
        }
        // attachments
        if matches!(k.kind, kinds::LANDING | kinds::TAG) {
            links.extend(att.answers.get(&k.hash).into_iter().flatten());
        }
        let canon = root_key.kind == kinds::LANDING;
        if k.kind == kinds::LANDING || k == root_key || (canon && k.kind == kinds::TAG) {
            links.extend(att.signatures.get(&k.hash).into_iter().flatten());
        }
        if canon && k.kind == kinds::LANDING {
            links.extend(att.tags.get(&k.hash).into_iter().flatten());
        }
        if k.kind == kinds::LANDING {
            links.extend(att.seals.get(&k.hash).into_iter().flatten());
            links.extend(att.deltas.get(&k.hash).into_iter().flatten());
        }
        if k.kind == kinds::CHANGE {
            links.extend(att.requests.get(&k.hash).into_iter().flatten());
        }
        // the carried shapes: the disputes of a landing and their resolutions, the check
        // requests of a change or proposal version and their reviews
        if k.kind == kinds::LANDING {
            links.extend(att.disputes.get(&k.hash).into_iter().flatten());
        }
        if k.kind == kinds::DISPUTE {
            links.extend(att.resolutions.get(&k.hash).into_iter().flatten());
        }
        links.extend(att.checks.get(&k).into_iter().flatten());
        if k.kind == kinds::CHECK_REQUEST {
            links.extend(att.verdicts.get(&k.hash).into_iter().flatten());
        }
        links.extend(att.applies.get(&k).into_iter().flatten());
        edges += links.len() as u64;
        if edges > max_edges {
            return Err(StreamError::limit(None, 0, LIMIT_GRAPH_EDGES));
        }
        for l in links {
            if l.kind != 0 {
                walk.reach(&*rec, l)?;
            }
        }
    }
    let outside = if root_key.kind == kinds::TAG {
        Reason::OutsideTagClosure
    } else {
        Reason::OutsideSyncClosure
    };
    match input_keys.iter().find(|k| !walk.reached.contains(k)) {
        Some(k) => Err(bad(outside, *k)),
        None => Ok(()),
    }
}

/// The state of one closure walk: what it reached, the incoming keys not reached yet, and the
/// keys left to expand, in-memory ones (`front`) apart from held ones (`back`).
struct Walk {
    reached: HashSet<ObjectKey>,
    wanted: HashSet<ObjectKey>,
    front: Vec<ObjectKey>,
    back: Vec<ObjectKey>,
    max_records: u64,
}

impl Walk {
    /// Reaches `k` once, within the record bound, and queues it to expand.
    fn reach(&mut self, rec: &dyn Records, k: ObjectKey) -> Result<(), StreamError> {
        if self.reached.contains(&k) {
            return Ok(());
        }
        if self.reached.len() as u64 >= self.max_records {
            return Err(StreamError::limit(None, 0, LIMIT_OBJECT_RECORDS));
        }
        let queue = if rec.in_memory(&k) {
            &mut self.front
        } else {
            &mut self.back
        };
        self.reached
            .try_reserve(1)
            .map_err(|_| StreamError::allocation(None, 0))?;
        queue
            .try_reserve(1)
            .map_err(|_| StreamError::allocation(None, 0))?;
        self.reached.insert(k);
        queue.push(k);
        self.wanted.remove(&k);
        Ok(())
    }
}

/// The writers' and fsck's view of a plan, as the receive checks see it: an incoming record is
/// in the plan's own batch (a take writes one batch), a record the source holds otherwise is
/// the holder's, and the seals and bound proposals are the incoming plans checked so far and
/// the holder's tables. A stream error of a lookup is kept in `failed`: the store error the
/// plan check returns then only stops it.
struct ContextLookup<'a> {
    rec: RefCell<&'a mut dyn Records>,
    holder: Option<&'a crate::StoreReader>,
    incoming: &'a [ObjectKey],
    bound: HashMap<Hash, Hash>,
    sealed: HashMap<Hash, Hash>,
    /// The incoming landings by the proposal version each lands, read once when a plan first
    /// asks.
    landings: RefCell<Option<HashMap<Hash, Hash>>>,
    failed: RefCell<Option<StreamError>>,
}

impl ContextLookup<'_> {
    /// `r`, with a stream error kept in `failed`.
    fn keep<T>(&self, r: Result<T, StreamError>) -> Result<T, StoreError> {
        r.map_err(|e| {
            *self.failed.borrow_mut() = Some(e);
            StoreError::Refused(String::new())
        })
    }

    /// Whether the record of `key` is incoming or the source holds it.
    fn holds(&self, key: &ObjectKey) -> Result<bool, StreamError> {
        Ok(self.incoming.binary_search(key).is_ok() || self.rec.borrow_mut().has(key)?)
    }

    /// The refusal of the record `key` that breaks `rule` (fsck's own text).
    fn broken(&self, key: ObjectKey, rule: &str) -> StreamError {
        let (n, offset) = self.rec.borrow().position(&key).unwrap_or((0, 0));
        StreamError::broken_rule(n, offset, rule).with_object(Some(key))
    }

    /// The error a failed plan check ends with: the kept stream error, else `e`'s.
    fn failure(&self, e: StoreError, key: ObjectKey) -> StreamError {
        self.failed
            .borrow_mut()
            .take()
            .unwrap_or_else(|| crate::closure::store_error(e, Some(key)))
    }
}

impl crate::plan::PlanLookup for ContextLookup<'_> {
    fn place(&self, kind: u8, h: &Hash) -> Result<PlanPlace, StoreError> {
        let key = ObjectKey { kind, hash: *h };
        if self.incoming.binary_search(&key).is_ok() {
            return Ok(PlanPlace::Batch);
        }
        Ok(if self.keep(self.rec.borrow_mut().has(&key))? {
            PlanPlace::Log
        } else {
            PlanPlace::Missing
        })
    }

    fn read(&self, kind: u8, h: &Hash) -> Result<(u16, Vec<u8>), StoreError> {
        let key = ObjectKey { kind, hash: *h };
        let record = self.keep(self.rec.borrow_mut().object_source().record(key))?;
        match record {
            // its encoding and body, as the plan lookups read it (`crate::codec`)
            Some(StreamRecord::Present {
                key,
                encoding,
                ref payload,
                ..
            }) => crate::codec::split(crate::codec::raw_kind(key.kind, encoding), payload)
                .map(|o| (o.version, o.body.to_vec()))
                .map_err(|e| StoreError::Decode(e.to_string())),
            // a removed record reads as removed, as fsck reads it: by the apply that removed it
            Some(StreamRecord::Dropped { apply, .. }) => {
                Err(StoreError::Redacted { request: apply })
            }
            None => Err(StoreError::NotFound(*h)),
        }
    }

    fn latest(&self, _: &str) -> Result<Option<Hash>, StoreError> {
        // a receiver has no view: its chains are checked as a holder's
        Ok(None)
    }

    fn bound(&self, p: &Hash) -> Result<Option<Hash>, StoreError> {
        if let Some(h) = self.bound.get(p) {
            return Ok(Some(*h));
        }
        match self.holder {
            Some(r) => Ok(r.index().plan_proposal(p)?.map(|(h, _)| h)),
            None => Ok(None),
        }
    }

    fn sealed(&self, l: &Hash) -> Result<Option<Hash>, StoreError> {
        if let Some(h) = self.sealed.get(l) {
            return Ok(Some(*h));
        }
        match self.holder {
            Some(r) => Ok(r.index().plan_seal(l)?.map(|(h, _)| h)),
            None => Ok(None),
        }
    }

    fn landing_here(&self, p: &Hash) -> Result<Option<Hash>, StoreError> {
        let landing = |h: &Hash| -> Result<Option<LandingRecord>, StoreError> {
            let key = ObjectKey {
                kind: kinds::LANDING,
                hash: *h,
            };
            // a kept value is what the decode below gives
            if let Some(d) = self.rec.borrow().kept(&key)
                && let Some(l) = d.value::<LandingRecord>()
            {
                return Ok(Some(l.clone()));
            }
            match self.read(kinds::LANDING, h) {
                Ok((version, b)) => Ok(crate::codec::decode_bounded_split::<LandingRecord>(
                    &crate::codec::ObjectBytes {
                        kind: kinds::LANDING,
                        version,
                        body: &b,
                    },
                )
                .ok()),
                Err(StoreError::Redacted { .. } | StoreError::NotFound(_)) => Ok(None),
                Err(e) => Err(e),
            }
        };
        if self.landings.borrow().is_none() {
            let from = self.incoming.partition_point(|k| k.kind < kinds::LANDING);
            let to = self.incoming.partition_point(|k| k.kind <= kinds::LANDING);
            let mut by = HashMap::new();
            self.keep(
                by.try_reserve(to - from)
                    .map_err(|_| StreamError::allocation(None, 0)),
            )?;
            for k in &self.incoming[from..to] {
                if let Some(l) = landing(&k.hash)? {
                    by.entry(l.proposal).or_insert(k.hash);
                }
            }
            *self.landings.borrow_mut() = Some(by);
        }
        if let Some(l) = self.landings.borrow().as_ref().and_then(|m| m.get(p)) {
            return Ok(Some(*l));
        }
        let Some(r) = self.holder else {
            return Ok(None);
        };
        let version = match self.read(kinds::PROPOSAL, p) {
            Ok((_, b)) => bounded::decode::<rdy_model::Proposal>(&b).ok(),
            Err(StoreError::Redacted { .. } | StoreError::NotFound(_)) => None,
            Err(e) => return Err(e),
        };
        for c in version.iter().flat_map(|v| &v.changes) {
            if let Some(l) = r.index().first_carrier(c, None)?
                && landing(&l)?.is_some_and(|x| x.proposal == *p)
            {
                return Ok(Some(l));
            }
        }
        Ok(None)
    }

    fn holder(&self) -> bool {
        true
    }
}

/// The decoded PLAN record `key` of `rec` (a whole version or a delta, by its own frame): its
/// kept value, else its frame decoded (`crate::plan_record::decode`); None when it is absent or
/// removed. A decode refusal names `key`.
fn plan_record_of(
    rec: &mut dyn Records,
    key: ObjectKey,
) -> Result<Option<crate::plan_record::PlanRecord>, StreamError> {
    if let Some(d) = rec.value(&key)?
        && let Some(r) = d.value::<crate::plan_record::PlanRecord>()
    {
        return Ok(Some(r.clone()));
    }
    let Some(StreamRecord::Present {
        encoding, payload, ..
    }) = rec.object_source().record(key)?
    else {
        return Ok(None);
    };
    let raw = crate::codec::raw_kind(key.kind, encoding);
    crate::plan_record::decode(raw, &payload)
        .map(|(r, _)| Some(r))
        .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(key)))
}

/// Checks the typed context of the incoming plans and plan answers before anything is written,
/// as fsck checks a holder's: each new PLAN keeps its chain, bound proposal and seal
/// (`crate::plan::invalid_context`) against the incoming records, the records `rec` holds and
/// the `holder`'s seal and proposal tables (a landing's plans find their landing among the
/// incoming landings or the holder's), and each new ANSWER keeps its typed target rule
/// (`crate::answer::invalid_targets`: a KeepSuspect names BLOCK versions only). Two different
/// seals of one landing, in the upload or against the holder, are `duplicate landing seal`; a
/// record the holder holds already is not incoming, so a repeated hash is accepted. `incoming`
/// is sorted. A break is E_BAD_RECORD with fsck's own text, `plan <h>: <reason>` or `answer <h>:
/// <reason>`. A take runs it over the upload and the holder; a checked stream with nothing held.
pub(crate) fn check_typed_context(
    rec: &mut dyn Records,
    holder: Option<&crate::StoreReader>,
    incoming: &[ObjectKey],
) -> Result<(), StreamError> {
    let mut look = ContextLookup {
        rec: RefCell::new(rec),
        holder,
        incoming,
        bound: HashMap::new(),
        sealed: HashMap::new(),
        landings: RefCell::new(None),
        failed: RefCell::new(None),
    };
    let grow = || StreamError::allocation(None, 0);
    // the carried shapes first: their structure and the bindings of what they name
    // (`crate::carried_records`), over the incoming records and the holder's
    for k in incoming.iter().copied() {
        if !crate::carried_records::may_carry(k.kind) {
            continue;
        }
        // the record's kept value gives the verdict its bytes would; with none, its bytes
        let local = look
            .rec
            .get_mut()
            .kept(&k)
            .and_then(|d| crate::carried_records::validate_local_value(k.kind, &d));
        let local = match local {
            Some(local) => local,
            None => {
                let record = look.rec.get_mut().object_source().record(k)?;
                let Some(r @ StreamRecord::Present { .. }) = record else {
                    continue;
                };
                let StreamRecord::Present { payload, .. } = &r else {
                    continue;
                };
                crate::carried_records::validate_local(r.raw_kind(), payload)
            }
        };
        if let Err(reason) = local {
            return Err(look.broken(k, &carried_text(k, reason)));
        }
        let mut source = StreamObjects(&mut **look.rec.get_mut(), None);
        let found = crate::carried_records::validate_refs(&mut source, k);
        if let Some(e) = source_failure(&mut source) {
            return Err(e);
        }
        match found {
            Ok(None) => {}
            Ok(Some(reason)) => return Err(look.broken(k, &carried_text(k, reason))),
            Err(e) => return Err(look.failure(e, k)),
        }
    }
    for k in incoming.iter().copied() {
        match k.kind {
            kinds::PLAN => {
                let Some(record) = plan_record_of(*look.rec.get_mut(), k)? else {
                    continue;
                };
                // a whole version reads alone; a delta hydrates through the one plan fold over
                // the incoming records and the holder's, before any check of its version
                let p = match record {
                    crate::plan_record::PlanRecord::Full(p) => Ok(p),
                    crate::plan_record::PlanRecord::Delta(_) => {
                        crate::plan::hydrate_for_check(&k.hash, &look)
                    }
                };
                let p = match p {
                    Ok(p) => p,
                    Err(e) => match e {
                        crate::plan_record::FoldError::Broken { reason, .. } => {
                            return Err(look.broken(k, &crate::plan::damage(&k.hash, reason)));
                        }
                        crate::plan_record::FoldError::Store(e) => {
                            return Err(look.failure(e, k));
                        }
                    },
                };
                let rule = match crate::plan::invalid_record(&p) {
                    Some(rule) => Some(rule),
                    None => crate::plan::invalid_context(&k.hash, &p, &look)
                        .map_err(|e| look.failure(e, k))?,
                };
                if let Some(rule) = rule {
                    return Err(look.broken(k, &crate::plan::damage(&k.hash, rule)));
                }
                match &p.seal {
                    Some(seal) => {
                        look.sealed.try_reserve(1).map_err(|_| grow())?;
                        look.sealed.entry(seal.landing).or_insert(k.hash);
                    }
                    None => {
                        if let Some(prop) = p.proposal {
                            look.bound.try_reserve(1).map_err(|_| grow())?;
                            look.bound.entry(prop).or_insert(k.hash);
                        }
                    }
                }
            }
            kinds::ANSWER => {
                let Some(a) = typed_rec::<Answer>(*look.rec.get_mut(), k)? else {
                    continue;
                };
                let is_block = |t: &Hash| {
                    look.holds(&ObjectKey {
                        kind: kinds::BLOCK,
                        hash: *t,
                    })
                };
                if let Some(rule) = crate::answer::invalid_targets(&a, is_block)? {
                    return Err(look.broken(k, &crate::answer::damage(&k.hash, rule)));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// [`check_typed_context`] of the `incoming` records of any record `source` whose links follow
/// `features`, against the `holder`'s tables (a hub move's push over its holder).
pub(crate) fn check_typed_context_of(
    source: &mut dyn ObjectSource,
    features: StoreFeatures,
    holder: Option<&crate::StoreReader>,
    incoming: &[ObjectKey],
) -> Result<(), StreamError> {
    check_typed_context(&mut Plain(source, features), holder, incoming)
}

/// The PLAN records of a canon state's take (D-4PV25): each whole version or delta decodes, a
/// delta folds over its carried chain, and each keeps its record rules
/// (`crate::plan::invalid_record`). Its links to records behind the frontier (`stable`,
/// `proposal`, its seal's version) are not checked here: the completion's full check checks them.
pub(crate) fn check_state_plans(
    rec: &mut dyn Records,
    incoming: &[ObjectKey],
) -> Result<(), StreamError> {
    let look = ContextLookup {
        rec: RefCell::new(rec),
        holder: None,
        incoming,
        bound: HashMap::new(),
        sealed: HashMap::new(),
        landings: RefCell::new(None),
        failed: RefCell::new(None),
    };
    for k in incoming.iter().copied().filter(|k| k.kind == kinds::PLAN) {
        let record = look.rec.borrow_mut().object_source().record(k)?;
        let Some(StreamRecord::Present {
            encoding, payload, ..
        }) = record
        else {
            continue;
        };
        let raw = crate::codec::raw_kind(k.kind, encoding);
        let p = match crate::plan_record::decode(raw, &payload)
            .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(k)))?
        {
            (crate::plan_record::PlanRecord::Full(p), _) => Ok(p),
            (crate::plan_record::PlanRecord::Delta(_), _) => {
                crate::plan::hydrate_for_check(&k.hash, &look)
            }
        };
        let p = match p {
            Ok(p) => p,
            Err(crate::plan_record::FoldError::Broken { reason, .. }) => {
                return Err(look.broken(k, &crate::plan::damage(&k.hash, reason)));
            }
            Err(crate::plan_record::FoldError::Store(e)) => return Err(look.failure(e, k)),
        };
        if let Some(rule) = crate::plan::invalid_record(&p) {
            return Err(look.broken(k, &crate::plan::damage(&k.hash, rule)));
        }
    }
    Ok(())
}

/// The text of a carried record refusal: `record {hash} (kind {kind}): {reason}`.
fn carried_text(k: ObjectKey, reason: &str) -> String {
    match crate::carried_records::refusal(&k.hash, k.kind, reason) {
        StoreError::Decode(m) => m,
        e => e.to_string(),
    }
}

/// The records of a stream's source as a [`crate::carried_records::CarriedSource`]: a present
/// record's encoding and body. A stream error stops the read; it is kept and returned by
/// [`source_failure`].
struct StreamObjects<'a>(&'a mut dyn Records, Option<StreamError>);

/// The stream error a [`StreamObjects`] read met, if any.
fn source_failure(s: &mut StreamObjects<'_>) -> Option<StreamError> {
    s.1.take()
}

impl crate::carried_records::CarriedSource for StreamObjects<'_> {
    fn kept(&mut self, key: ObjectKey) -> Option<Arc<DecodedRecord>> {
        self.0.kept(&key)
    }

    fn object(&mut self, key: ObjectKey) -> Result<Option<(u16, Vec<u8>)>, StoreError> {
        match self.0.object_source().record(key) {
            Ok(Some(StreamRecord::Present {
                key,
                encoding,
                payload,
            })) => {
                let raw = crate::codec::raw_kind(key.kind, encoding);
                let o = crate::codec::split(raw, &payload)
                    .map_err(|e| StoreError::Decode(e.to_string()))?;
                Ok(Some((o.version, o.body.to_vec())))
            }
            Ok(_) => Ok(None),
            Err(e) => {
                self.1 = Some(e);
                Err(StoreError::Refused(
                    "the carried record check stopped".into(),
                ))
            }
        }
    }
}

/// Checks each apply of `applies` by its portable proof over the source, and returns what each
/// one authorizes, by apply hash.
pub(crate) fn check_applies(
    rec: &mut dyn Records,
    applies: impl IntoIterator<Item = Hash>,
) -> Result<BTreeMap<Hash, PortableRemoval>, StreamError> {
    let mut out = BTreeMap::new();
    for a in applies {
        out.insert(a, sync_proof::check(rec.object_source(), a)?);
    }
    Ok(out)
}

/// [`check_applies`] of a canon state's take (D-4PV25): each apply by
/// [`sync_proof::check_carried_state`], whose landing is a frontier edge.
pub(crate) fn check_state_applies(
    rec: &mut dyn Records,
    applies: impl IntoIterator<Item = Hash>,
) -> Result<BTreeMap<Hash, PortableRemoval>, StreamError> {
    let mut out = BTreeMap::new();
    for a in applies {
        out.insert(a, sync_proof::check_carried_state(rec.object_source(), a)?);
    }
    Ok(out)
}

/// The approved tuples of each key: those of the `held` approvals in their order, then those of
/// the `incoming` ones in apply order.
pub(crate) fn approved_tuples<'a>(
    held: impl IntoIterator<Item = (Hash, &'a PortableRemoval)>,
    incoming: &BTreeMap<Hash, PortableRemoval>,
) -> BTreeMap<ObjectKey, Vec<(Hash, RemovalObject)>> {
    let mut approved: BTreeMap<ObjectKey, Vec<(Hash, RemovalObject)>> = BTreeMap::new();
    for (h, r) in held {
        for (k, t) in &r.objects {
            approved.entry(*k).or_default().push((h, *t));
        }
    }
    for (h, r) in incoming {
        for (k, t) in &r.objects {
            approved.entry(*k).or_default().push((*h, *t));
        }
    }
    approved
}

/// Whether a dropped record in `encoding` names the encoding its residue records as
/// its source encoding (`crate::redaction::source_encoding`, the rule of
/// `crate::redaction::marker_agrees`): a blob chunk (no residue) is encoding 0. A removed
/// change keeps its own encoding, so a frame written from the record keeps its raw kind.
pub(crate) fn drop_encoding_agrees(encoding: u16, residue: Option<&RedactionResidue>) -> bool {
    match residue {
        Some(r) => crate::redaction::source_encoding(r) == Some(encoding),
        None => encoding == 0,
    }
}

/// Whether dropped record `d` of `key` fits the removal its apply validated (`removal`): that
/// removal approves exactly the record's length and residue.
pub(crate) fn drop_fits(removal: Option<&PortableRemoval>, key: &ObjectKey, d: &Drop) -> bool {
    removal
        .and_then(|r| r.objects.get(key))
        .is_some_and(|t| t.len == d.original_len && t.residue == d.residue)
}

/// The one tuple of `key` over every approval and every dropped representation `drops`: two or
/// more (or none) is `invalid removal proof`.
pub(crate) fn one_tuple<'a>(
    approved: &BTreeMap<ObjectKey, Vec<(Hash, RemovalObject)>>,
    key: &ObjectKey,
    drops: impl IntoIterator<Item = &'a Drop>,
) -> Result<RemovalObject, StreamError> {
    let mut tuples: BTreeSet<(u32, Option<Hash>)> = BTreeSet::new();
    for (_, t) in approved.get(key).into_iter().flatten() {
        tuples.insert((t.len, t.residue));
    }
    for d in drops {
        tuples.insert((d.original_len, d.residue));
    }
    match tuples.into_iter().collect::<Vec<_>>()[..] {
        [(len, residue)] => Ok(RemovalObject { len, residue }),
        _ => Err(bad(Reason::InvalidRemovalProof, *key)),
    }
}

/// The relay answer of each TAG object of the source that has one among the incoming records
/// (tag hash to answer hash): an incoming answer of act `tag`, item `tag:<name>` and targets
/// exactly that TAG object, whose name is `<name>` (`crate::holder::is_relay_answer_of`). An
/// answer to a tag of the same name that targets another tag object is not that tag's. Two
/// relay answers of one tag object refuse at the second.
pub(crate) fn relay_answers(
    rec: &mut dyn Records,
    input_keys: &[ObjectKey],
) -> Result<BTreeMap<Hash, Hash>, StreamError> {
    let mut out: BTreeMap<Hash, Hash> = BTreeMap::new();
    for k in input_keys.iter().filter(|k| k.kind == kinds::ANSWER) {
        let Some(a) = typed_rec::<Answer>(&mut *rec, *k)? else {
            continue;
        };
        let [tag] = a.targets[..] else {
            continue;
        };
        if a.act != rdy_model::AnswerAct::Tag {
            continue;
        }
        // the tag object of the incoming records, or one the receiver holds already
        let tag_key = ObjectKey {
            kind: kinds::TAG,
            hash: tag,
        };
        let Some(t) = typed_rec::<Tag>(&mut *rec, tag_key)? else {
            continue;
        };
        if !crate::holder::is_relay_answer_of(&a, &tag, &t.name) {
            continue;
        }
        if out.contains_key(&tag) {
            return Err(bad(Reason::OutsideTagClosure, *k));
        }
        out.insert(tag, k.hash);
    }
    Ok(out)
}

/// The block versions the approvals `approved` cover.
pub(crate) fn approved_block_versions(
    approved: &BTreeMap<ObjectKey, Vec<(Hash, RemovalObject)>>,
) -> HashSet<Hash> {
    approved
        .keys()
        .filter(|k| k.kind == kinds::BLOCK)
        .map(|k| k.hash)
        .collect()
}

/// The take's step 7 for one present record that no approval covers: whether `key` is a CHANGE
/// whose payload embeds one of the approved block versions `versions` (a Create or Update that
/// writes it). Such a change needs its own approval (`TakeError::UncoveredChange`). A payload
/// that does not decode as a change embeds nothing.
pub(crate) fn embeds_approved(r: &StreamRecord, versions: &HashSet<Hash>) -> bool {
    r.key().kind == kinds::CHANGE
        && !versions.is_empty()
        && r.typed::<rdy_model::Change>()
            .is_some_and(|c| c.is_ok_and(|c| crate::redaction_import::embeds(&c, versions)))
}

/// The take's step 7 over the incoming records with nothing held: the first key of `input_keys`
/// (in key order) that is a present CHANGE no approval of `approved` covers and that embeds an
/// approved block version ([`embeds_approved`]). None when there is none.
pub(crate) fn uncovered_change(
    rec: &mut dyn Records,
    approved: &BTreeMap<ObjectKey, Vec<(Hash, RemovalObject)>>,
    input_keys: &[ObjectKey],
) -> Result<Option<Hash>, StreamError> {
    let versions = approved_block_versions(approved);
    if versions.is_empty() {
        return Ok(None);
    }
    let mut keys: Vec<&ObjectKey> = input_keys
        .iter()
        .filter(|k| k.kind == kinds::CHANGE && !approved.contains_key(k))
        .collect();
    keys.sort_unstable();
    for key in keys {
        // a kept change is the value `embeds_approved` decodes
        if let Some(d) = rec.value(key)?
            && let Some(c) = d.value::<rdy_model::Change>()
        {
            if crate::redaction_import::embeds(c, &versions) {
                return Ok(Some(key.hash));
            }
            continue;
        }
        if let Some(r @ StreamRecord::Present { .. }) = rec.object_source().record(*key)?
            && embeds_approved(&r, &versions)
        {
            return Ok(Some(key.hash));
        }
    }
    Ok(None)
}

/// What the checks of a complete upload with nothing held found: its facts, every apply's
/// validated removal and the approved tuples of each key.
pub(crate) struct Complete {
    pub(crate) facts: RootedFacts,
    /// The root TAG, for a stream rooted at one.
    pub(crate) tag: Option<Tag>,
    pub(crate) incoming: BTreeMap<Hash, PortableRemoval>,
    pub(crate) approved: BTreeMap<ObjectKey, Vec<(Hash, RemovalObject)>>,
}

impl Complete {
    /// The facts of a stream rooted at a TAG.
    fn upload_facts(&self) -> Result<UploadFacts, StreamError> {
        let root_key = self.facts.root;
        let root = self.tag.clone().ok_or_else(|| missing(root_key))?;
        Ok(UploadFacts {
            repo_id: self.facts.repo_id,
            root_hash: root_key.hash,
            root,
            objects: self.facts.objects.clone(),
            relay_answers: self.facts.relay_answers.clone(),
            features: self.facts.features.clone(),
        })
    }
}

/// What the checks of a history stream rooted at a LANDING found ([`CheckedStream::open_rooted`]):
/// the repo, the root's key, every key (sorted), the relay answers and the features the header
/// declares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootedFacts {
    pub repo_id: rdy_model::RepoId,
    pub root: ObjectKey,
    pub objects: Vec<ObjectKey>,
    pub relay_answers: BTreeMap<Hash, Hash>,
    pub features: StoreFeatures,
}

/// Why [`CheckedStream::open_rooted`] refused a stream.
#[derive(Debug)]
pub enum RootedError {
    /// The header is not a canon history rooted at the landing asked for: the root it names.
    Root(ObjectKey),
    /// Any refusal of the stream's checks.
    Stream(StreamError),
}

impl From<StreamError> for RootedError {
    fn from(e: StreamError) -> RootedError {
        RootedError::Stream(e)
    }
}

/// How [`complete`] reads the dropped representations of one incoming key.
type DropsOf<'a> = dyn FnMut(&mut dyn Records, &ObjectKey) -> Result<Vec<Drop>, StreamError> + 'a;

/// The checks of [`check_complete`], over `rec`, with the dropped representations each incoming
/// key has (`drops`).
fn complete(
    rec: &mut dyn Records,
    headers: &[StreamHeader],
    input_keys: &[ObjectKey],
    drops: &mut DropsOf<'_>,
    tag_root: bool,
) -> Result<Complete, StreamError> {
    let done = complete_checks(rec, headers, input_keys, drops, tag_root);
    phase(Phase::Opened);
    done
}

/// The checks of [`complete`], in their order.
fn complete_checks(
    rec: &mut dyn Records,
    headers: &[StreamHeader],
    input_keys: &[ObjectKey],
    drops: &mut DropsOf<'_>,
    tag_root: bool,
) -> Result<Complete, StreamError> {
    let Some(header) = headers.first() else {
        return Err(StreamError::bad_record(0, 0, Reason::NoBatchFiles));
    };
    for h in &headers[1..] {
        if (h.repo_id, h.purpose, h.tag, &h.features)
            != (header.repo_id, header.purpose, header.tag, &header.features)
        {
            return Err(StreamError::bad_record(
                0,
                crate::sync_stream::MAGIC.len() as u64 + 4,
                Reason::BatchHeaderDiffers,
            ));
        }
    }
    let mut keys: Vec<ObjectKey> = input_keys.to_vec();
    keys.sort_unstable();
    keys.dedup();
    // every prerequisite of every header is a record of the source
    let prerequisites: BTreeSet<ObjectKey> = headers
        .iter()
        .flat_map(|h| h.prerequisites.iter().copied())
        .collect();
    phase(Phase::Prerequisites);
    check_prerequisites(rec, &prerequisites)?;
    // the root, and the closure: a TAG decodes; a landing root is a record of the closure
    let root_key = header.root();
    phase(Phase::Root);
    let root = match tag_root {
        true => Some(root_tag(rec, root_key)?),
        false => None,
    };
    phase(Phase::Closure);
    check_closure(rec, root_key, root.as_ref(), &keys)?;
    phase(Phase::Deltas);
    check_snapshot_deltas(rec, &header.features, &keys)?;
    // the typed context of the plans and plan answers
    phase(Phase::Context);
    check_typed_context(rec, None, &keys)?;
    // the approvals: every apply's proof
    phase(Phase::Applies);
    let incoming = check_applies(
        rec,
        keys.iter()
            .filter(|k| k.kind == kinds::REDACTION_APPLY)
            .map(|k| k.hash),
    )?;
    let approved = approved_tuples([], &incoming);
    // every dropped record names a validated apply that approves its exact tuple
    phase(Phase::Drops);
    let mut dropped: Vec<(ObjectKey, Vec<Drop>)> = Vec::new();
    for key in keys
        .iter()
        .filter(|k| crate::redaction::is_removable(k.kind))
    {
        let ds = drops(rec, key)?;
        for d in &ds {
            if !drop_fits(incoming.get(&d.apply), key, d) {
                return Err(bad(Reason::InvalidRemovalProof, *key));
            }
        }
        if !ds.is_empty() {
            dropped.push((*key, ds));
        }
    }
    // each key the stream approves or drops has one tuple
    let incoming_keys: BTreeSet<ObjectKey> = incoming
        .values()
        .flat_map(|r| r.objects.keys().copied())
        .collect();
    let no_drops: Vec<Drop> = Vec::new();
    for key in &incoming_keys {
        let ds = dropped
            .binary_search_by(|(k, _)| k.cmp(key))
            .map_or(&no_drops, |i| &dropped[i].1);
        one_tuple(&approved, key, ds)?;
    }
    for (key, ds) in &dropped {
        one_tuple(&approved, key, ds)?;
    }
    phase(Phase::Relay);
    let relay = relay_answers(rec, &keys)?;
    Ok(Complete {
        facts: RootedFacts {
            repo_id: header.repo_id,
            root: root_key,
            objects: keys,
            relay_answers: relay,
            features: header.features.clone(),
        },
        tag: root,
        incoming,
        approved,
    })
}

/// Checks that the records of `source` make one complete upload with nothing held, as a take
/// checks the union of an upload's batch files: every prerequisite of every header is a record
/// of `source` (else E_UNRESOLVED_REF `stream prerequisite <key> is missing`, for the first
/// missing key in key order), the headers agree, the root TAG decodes, every key of
/// `input_keys` (the incoming objects) is in the root's closure, every PLAN and ANSWER among
/// them keeps its typed context ([`check_typed_context`]), every apply among them passes
/// its portable proof, every dropped record names a validated apply that approves its exact
/// tuple, and each approved or dropped key has one tuple. A record of `source` that is not in
/// `input_keys` is not incoming, and is never required to be reached. Returns the facts a take
/// gives its caller: the repo, the root, every incoming key (sorted) and the relay answers.
///
/// The batch rules of each file (`sync_stream::check_batch`) are the caller's to run first.
pub fn check_complete(
    source: &mut dyn ObjectSource,
    headers: &[StreamHeader],
    input_keys: &[ObjectKey],
) -> Result<UploadFacts, StreamError> {
    let features = headers
        .first()
        .map_or_else(|| StoreFeatures::of(vec![]), |h| h.features.clone());
    let mut rec = Plain(source, features);
    let mut drops =
        |rec: &mut dyn Records, key: &ObjectKey| match rec.object_source().record(*key)? {
            Some(StreamRecord::Dropped {
                encoding,
                original_len,
                apply,
                residue,
                ..
            }) => Ok(vec![Drop {
                encoding,
                original_len,
                apply,
                residue,
            }]),
            _ => Ok(vec![]),
        };
    complete(&mut rec, headers, input_keys, &mut drops, true)?.upload_facts()
}

/// Where a stream holds one record: a present record's number, frame offset and payload length,
/// or a dropped record's descriptor.
#[derive(Clone, Copy, Debug)]
enum Place {
    Present {
        record: u64,
        offset: u64,
        len: u32,
        encoding: u16,
    },
    Dropped(Drop),
}

/// One checked batch's records by key, read again from the input when a read needs them.
struct Indexed<R> {
    input: RefCell<R>,
    index: BTreeMap<ObjectKey, Place>,
    /// The approved removal that covers each key it covers: the first apply, its tuple and the
    /// source encoding its residue records.
    masked: BTreeMap<ObjectKey, (Hash, RemovalObject, u16)>,
    /// The request that removed each object an approved request removes or names.
    removed: BTreeMap<ObjectKey, Hash>,
    /// Each landing's snapshot delta, built once from the typed delta records the stream holds
    /// (`crate::snapshot`): a stream has no index to ask.
    deltas: RefCell<Option<BTreeMap<Hash, Hash>>>,
    /// The features the stream's header declares: its records' links follow them.
    features: StoreFeatures,
    /// The records the checks of the open read, kept for its later checks ([`RecordCache`]);
    /// None once the stream is opened.
    cache: RefCell<Option<RecordCache>>,
}

impl<R: Read + Seek> Indexed<R> {
    /// The record of `key`: a covered key as its dropped identity, a present record read again
    /// from its frame (its header must still be the frame indexed, and its payload its hash), a
    /// dropped one as its descriptor.
    fn read(&self, key: ObjectKey) -> Result<Option<StreamRecord>, StreamError> {
        if let Some((apply, t, encoding)) = self.masked.get(&key) {
            return Ok(Some(StreamRecord::Dropped {
                key,
                encoding: *encoding,
                original_len: t.len,
                apply: *apply,
                residue: t.residue,
            }));
        }
        match self.index.get(&key) {
            None => Ok(None),
            Some(Place::Dropped(d)) => Ok(Some(StreamRecord::Dropped {
                key,
                encoding: d.encoding,
                original_len: d.original_len,
                apply: d.apply,
                residue: d.residue,
            })),
            Some(Place::Present {
                record,
                offset,
                len,
                encoding,
            }) => {
                if let Some(cache) = self.cache.borrow().as_ref()
                    && let Some(k) = cache.kept.get(&key)
                {
                    count(|n| n.hits += 1);
                    return Ok(Some(StreamRecord::Present {
                        key,
                        encoding: k.encoding,
                        payload: k.payload.clone(),
                    }));
                }
                count_read();
                let payload = self.frame(key, *encoding, *record, *offset, *len)?;
                if let Some(cache) = self.cache.borrow_mut().as_mut() {
                    cache.keep(key, *encoding, &payload);
                }
                Ok(Some(StreamRecord::Present {
                    key,
                    encoding: *encoding,
                    payload,
                }))
            }
        }
    }

    /// The payload of the present frame of `key` at `offset`, checked against what was indexed.
    fn frame(
        &self,
        key: ObjectKey,
        encoding: u16,
        record: u64,
        offset: u64,
        len: u32,
    ) -> Result<Vec<u8>, StreamError> {
        let changed = || {
            StreamError::bad_record(record, offset, Reason::InputChangedDuringTake)
                .with_object(Some(key))
        };
        let io =
            |e: std::io::Error| StreamError::io(Some(record), offset, &e).with_object(Some(key));
        let mut input = self.input.borrow_mut();
        input.seek(SeekFrom::Start(offset)).map_err(io)?;
        // a short read is input that changed; any other read failure stays an I/O failure
        let read = |e: std::io::Error| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                changed()
            } else {
                io(e)
            }
        };
        let mut head = [0u8; HEADER as usize];
        input.read_exact(&mut head).map_err(read)?;
        let got = u32::from_le_bytes(head[0..4].try_into().expect("4 bytes"));
        if got != len
            || head[4] != crate::codec::raw_kind(key.kind, encoding)
            || head[5..37] != key.hash.0
        {
            return Err(changed());
        }
        let mut payload = Vec::new();
        payload
            .try_reserve_exact(len as usize)
            .map_err(|_| StreamError::allocation(Some(record), offset).with_object(Some(key)))?;
        payload.resize(len as usize, 0);
        input.read_exact(&mut payload).map_err(read)?;
        if Hash::of(&payload) != key.hash {
            return Err(changed());
        }
        Ok(payload)
    }
}

impl<R: Read + Seek> Indexed<R> {
    /// The decoded value of `key`'s present record that the open's cache keeps, with no read
    /// and no decode; None for a covered key, one that is not present, and one whose value is
    /// not kept.
    fn kept(&self, key: &ObjectKey) -> Option<Arc<DecodedRecord>> {
        if self.masked.contains_key(key) {
            return None;
        }
        let cache = self.cache.borrow();
        let value = cache.as_ref()?.kept.get(key)?.value.clone()?;
        count(|n| n.decoded_hits += 1);
        Some(value)
    }

    /// The decoded value of `key`'s present record, while the open's checks run and the kind
    /// is one the cache keeps: the kept value, else the record read ([`Indexed::read`]) and
    /// decoded once by the batch check's decoder ([`DecodedRecord::decode`]), the value kept
    /// when it fits. A decode refusal is the record's, naming `key`, as a typed read's. None
    /// otherwise: the caller reads and decodes the record as it did before.
    fn value(&self, key: &ObjectKey) -> Result<Option<Arc<DecodedRecord>>, StreamError> {
        if let Some(v) = self.kept(key) {
            return Ok(Some(v));
        }
        if self.cache.borrow().is_none()
            || !CACHED_KINDS.contains(&key.kind)
            || self.masked.contains_key(key)
            || !matches!(self.index.get(key), Some(Place::Present { .. }))
        {
            return Ok(None);
        }
        let Some(r @ StreamRecord::Present { .. }) = self.read(*key)? else {
            return Ok(None);
        };
        let value = DecodedRecord::decode(&r)
            .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(*key)))?;
        let value = Arc::new(value);
        if let Some(cache) = self.cache.borrow_mut().as_mut() {
            cache.keep_value(key, &value);
        }
        Ok(Some(value))
    }
}

impl<R: Read + Seek> ObjectSource for Indexed<R> {
    fn record(&mut self, key: ObjectKey) -> Result<Option<StreamRecord>, StreamError> {
        self.read(key)
    }

    fn snapshot_delta_of(&mut self, landing: &Hash) -> Result<Option<Hash>, StreamError> {
        self.delta_of(landing)
    }
}

impl<R: Read + Seek> Indexed<R> {
    /// The delta of `landing` among the stream's records: the association is built from the
    /// typed delta records on first use and kept for the stream's life.
    fn delta_of(&self, landing: &Hash) -> Result<Option<Hash>, StreamError> {
        if let Some(by) = self.deltas.borrow().as_ref() {
            return Ok(by.get(landing).copied());
        }
        let by = crate::snapshot::associate_deltas(self.index.keys(), |k| {
            match self.read(k)?.as_ref().and_then(StreamRecord::typed) {
                Some(r) => r
                    .map(Some)
                    .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(k))),
                None => Ok(None),
            }
        })?;
        let found = by.get(landing).copied();
        *self.deltas.borrow_mut() = Some(by);
        Ok(found)
    }
}

impl<R: Read + Seek> Records for Indexed<R> {
    fn object_source(&mut self) -> &mut dyn ObjectSource {
        self
    }

    fn has(&mut self, key: &ObjectKey) -> Result<bool, StreamError> {
        Ok(self.index.contains_key(key))
    }

    fn position(&self, key: &ObjectKey) -> Option<(u64, u64)> {
        match self.index.get(key) {
            Some(Place::Present { record, offset, .. }) => Some((*record, *offset)),
            _ => None,
        }
    }

    fn links(&mut self, key: ObjectKey) -> Result<Option<Vec<ObjectRef>>, StreamError> {
        match self.index.get(&key) {
            None => Ok(None),
            // a chunk names nothing; its bytes are not read for that
            Some(Place::Present { .. }) if key.kind == kinds::BLOB_CHUNK => Ok(Some(vec![])),
            Some(_) => {
                // a present record's links read from its one decoded value, kept for the
                // later checks: the links `record_links` gives (a present record has no proof)
                if let Some(d) = self.value(&key)? {
                    return crate::object_refs::portable_refs_of_decoded(&self.features, &d)
                        .map(Some)
                        .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(key)));
                }
                match self.read(key)? {
                    Some(r) => record_links(key, &r, &self.features).map(Some),
                    None => Ok(None),
                }
            }
        }
    }

    fn value(&mut self, key: &ObjectKey) -> Result<Option<Arc<DecodedRecord>>, StreamError> {
        Indexed::value(self, key)
    }

    fn kept(&self, key: &ObjectKey) -> Option<Arc<DecodedRecord>> {
        Indexed::kept(self, key)
    }
}

/// One sync batch, checked whole before anything reads it, as a take checks an upload with
/// nothing held (see the module docs), and then a source of its records. The input is read
/// again, a record at a time, whenever a read needs a payload. `F` is what the checks found: a
/// tag history's [`UploadFacts`] ([`CheckedStream::open`]), or a canon history's
/// [`RootedFacts`] ([`CheckedStream::open_rooted`]).
pub struct CheckedStream<R: Read + Seek, F = UploadFacts> {
    records: Indexed<R>,
    facts: F,
    /// The first present change that embeds an approved block version and that no approval
    /// covers (the take's step 7).
    uncovered: Option<Hash>,
}

impl<R: Read + Seek> CheckedStream<R, RootedFacts> {
    /// [`CheckedStream::open`] of a canon history stream rooted at `landing`, with nothing
    /// known: the header must be a `canon_history` header whose root is `landing`, else
    /// [`RootedError::Root`] with the root the header names, before any object record is read.
    /// Then every check of [`CheckedStream::open`], with the landing as the closure's root.
    pub fn open_rooted(input: R, landing: Hash) -> Result<Self, RootedError> {
        Self::open_history(input, StreamPurpose::CanonHistory, landing)
    }

    /// [`CheckedStream::open_rooted`] of a view history stream rooted at the view op `op`, with
    /// nothing known (D-V9RF5): the header must be a `view_history` header whose root is `op`,
    /// else [`RootedError::Root`] with the root the header names, before any object record is
    /// read. Then every check of [`CheckedStream::open`], with the op as the closure's root.
    pub fn open_view_rooted(input: R, op: Hash) -> Result<Self, RootedError> {
        Self::open_history(input, StreamPurpose::ViewHistory, op)
    }

    /// The history stream of `purpose` rooted at `root` (see [`CheckedStream::open_rooted`]).
    fn open_history(input: R, purpose: StreamPurpose, root: Hash) -> Result<Self, RootedError> {
        let want = ObjectKey {
            kind: purpose.root_kind(),
            hash: root,
        };
        let opened = open_checked(input, false, |h: &StreamHeader| {
            if h.purpose == purpose && h.root() == want {
                Ok(())
            } else {
                Err(RootedError::Root(h.root()))
            }
        })?;
        Ok(CheckedStream {
            records: opened.records,
            facts: opened.done.facts,
            uncovered: opened.uncovered,
        })
    }

    /// The state of the root landing: its snapshot and each of its blocks by id, as
    /// [`CheckedStream::materialize_tag`] reads a tag's.
    pub fn materialize_root(
        &self,
    ) -> Result<(StateSnapshot, BTreeMap<BlockId, Block>), StreamError> {
        self.materialize_at(self.facts.root.hash)
    }

    /// Whether the stream holds block version `version`: a record of the batch, present or
    /// dropped.
    pub fn holds_version(&self, version: &Hash) -> bool {
        let key = ObjectKey {
            kind: kinds::BLOCK,
            hash: *version,
        };
        self.facts.objects.binary_search(&key).is_ok()
    }

    /// The state of landing `base`'s snapshot (an empty state for none) with each row of `rows`
    /// applied: a version sets its block's version, none removes the block (D-V9RF5). Each
    /// block reads as [`CheckedStream::materialize_tag`] reads a tag's; a version of another
    /// block is E_BAD_RECORD.
    pub fn materialize_rows(
        &self,
        base: Option<Hash>,
        rows: &BTreeMap<BlockId, Option<Hash>>,
    ) -> Result<(StateSnapshot, BTreeMap<BlockId, Block>), StreamError> {
        let mut snapshot = match base {
            Some(landing) => self.landing_snapshot(landing)?.0,
            None => StateSnapshot::default(),
        };
        for (id, version) in rows {
            match version {
                Some(v) => snapshot.blocks.insert(id.clone(), *v),
                None => snapshot.blocks.remove(id),
            };
        }
        let state = snapshot.id();
        let blocks = self.blocks_of(&snapshot, state)?;
        Ok((snapshot, blocks))
    }
}

/// One batch [`open_checked`] checked: its records, masked; the take's step 7 finding; and what
/// the checks found.
struct Opened<R> {
    records: Indexed<R>,
    uncovered: Option<Hash>,
    done: Complete,
}

/// Opens and checks the batch `input` holds (see [`CheckedStream::open`]), its root a TAG when
/// `tag_root`: `on_header` runs once the header is read, before any object record.
fn open_checked<R: Read + Seek, E: From<StreamError>>(
    mut input: R,
    tag_root: bool,
    on_header: impl FnOnce(&StreamHeader) -> Result<(), E>,
) -> Result<Opened<R>, E> {
    input
        .seek(SeekFrom::Start(0))
        .map_err(|e| StreamError::io(Some(0), 0, &e))?;
    let mut index: BTreeMap<ObjectKey, Place> = BTreeMap::new();
    phase(Phase::Batch);
    let report = check_batch_with(&mut input, on_header, |n, offset, r, _| {
        let place = match r {
            StreamRecord::Present {
                payload, encoding, ..
            } => Place::Present {
                record: n,
                offset,
                len: payload.len() as u32,
                encoding: *encoding,
            },
            StreamRecord::Dropped {
                encoding,
                original_len,
                apply,
                residue,
                ..
            } => Place::Dropped(Drop {
                encoding: *encoding,
                original_len: *original_len,
                apply: *apply,
                residue: *residue,
            }),
        };
        index.insert(r.key(), place);
        Ok::<(), E>(())
    });
    phase(Phase::Opened);
    let report = report?;
    let keys: Vec<ObjectKey> = index.keys().copied().collect();
    let mut records = Indexed {
        input: RefCell::new(input),
        index,
        masked: BTreeMap::new(),
        removed: BTreeMap::new(),
        deltas: RefCell::new(None),
        features: report.header.features.clone(),
        cache: RefCell::new(Some(RecordCache::new())),
    };
    // the index answers the dropped representations, with no read
    let dropped: BTreeMap<ObjectKey, Drop> = records
        .index
        .iter()
        .filter_map(|(k, p)| match p {
            Place::Dropped(d) => Some((*k, *d)),
            Place::Present { .. } => None,
        })
        .collect();
    let mut from_index =
        |_: &mut dyn Records, key: &ObjectKey| Ok(dropped.get(key).copied().into_iter().collect());
    let done = complete(
        &mut records,
        std::slice::from_ref(&report.header),
        &keys,
        &mut from_index,
        tag_root,
    )?;
    // the take's step 7 over the incoming records; it reads no key an approval covers
    phase(Phase::Uncovered);
    let uncovered = uncovered_change(&mut records, &done.approved, &keys);
    phase(Phase::Opened);
    let uncovered = uncovered?;
    drop(keys);
    phase(Phase::Mask);
    let masked = records.mask(&done);
    phase(Phase::Opened);
    masked?;
    // the checks are done: every later read goes to the input again
    *records.cache.get_mut() = None;
    Ok(Opened {
        records,
        uncovered,
        done,
    })
}

impl<R: Read + Seek> CheckedStream<R> {
    /// Checks the batch `input` holds, from its first byte: every rule of
    /// `sync_stream::check_batch` (framing, hashes, bounded typed records, record rules, trailer,
    /// end of file, order and exact prerequisites), then [`check_complete`] with nothing held,
    /// its records as the incoming ones. A batch with prerequisites is E_UNRESOLVED_REF for its
    /// first one. Each record approved removals cover then reads as its dropped identity.
    ///
    /// The take's step 7 is not a stream error: `open` records it, and a caller that reads the
    /// stream must refuse it as a take does ([`CheckedStream::uncovered_change`]).
    pub fn open(input: R) -> Result<CheckedStream<R>, StreamError> {
        let opened = open_checked(input, true, |_: &StreamHeader| Ok::<(), StreamError>(()))?;
        let facts = opened.done.upload_facts()?;
        Ok(CheckedStream {
            records: opened.records,
            facts,
            uncovered: opened.uncovered,
        })
    }

    /// The state the root TAG names: its landing's snapshot and each of its blocks by id. A
    /// removed block version reads as the stub its approved residue gives, with its original
    /// version hash; one no residue describes reads as nothing.
    pub fn materialize_tag(
        &self,
    ) -> Result<(StateSnapshot, BTreeMap<BlockId, Block>), StreamError> {
        self.materialize_at(self.facts.root.landing)
    }
}

impl<R: Read + Seek, F> CheckedStream<R, F> {
    /// What the checks found: the repo, the root and its hash (a tag history's root TAG), every
    /// key (sorted) and the relay answers.
    pub fn facts(&self) -> &F {
        &self.facts
    }

    /// The take's step 7 with nothing held: the first CHANGE of the stream, in key order, that
    /// is present, that no approval covers, and that embeds a block version an approval of the
    /// stream removes. A take refuses such a stream (`TakeError::UncoveredChange` with this
    /// hash), so a reader must too: the change would keep the removed content readable. None
    /// when there is none.
    pub fn uncovered_change(&self) -> Option<Hash> {
        self.uncovered
    }

    /// Whether the stream holds a record of `key`, present or dropped.
    pub fn holds(&self, key: &ObjectKey) -> bool {
        self.records.index.contains_key(key)
    }

    /// The record of `key`, as [`ObjectSource::record`] gives it.
    pub fn read(&self, key: ObjectKey) -> Result<Option<StreamRecord>, StreamError> {
        self.records.read(key)
    }

    /// The approved request that removed the object `key`: one that removes its record, or one
    /// whose manifest names it (a block version or a blob manifest, which a removal marks and
    /// never drops). None when no approved removal of the stream does. The first such apply in
    /// apply order answers, as a take masks it.
    pub fn redaction_of(&self, key: &ObjectKey) -> Option<Hash> {
        self.records.removed.get(key).copied()
    }

    /// The state landing `landing` of the stream names: its snapshot and each of its blocks by
    /// id. A removed block version reads as the stub its approved residue gives, with its
    /// original version hash; one no residue describes reads as nothing.
    fn materialize_at(
        &self,
        landing: Hash,
    ) -> Result<(StateSnapshot, BTreeMap<BlockId, Block>), StreamError> {
        let (snapshot, state) = self.landing_snapshot(landing)?;
        let blocks = self.blocks_of(&snapshot, state)?;
        Ok((snapshot, blocks))
    }

    /// The snapshot of landing `landing` of the stream, with its state hash: the held
    /// SNAPSHOT, or the fold of the stream's deltas (`crate::snapshot`).
    fn landing_snapshot(&self, landing: Hash) -> Result<(StateSnapshot, Hash), StreamError> {
        let landing_key = ObjectKey {
            kind: kinds::LANDING,
            hash: landing,
        };
        let landing: LandingRecord = self
            .typed(landing_key)?
            .ok_or_else(|| StreamError::unresolved(0, 0, landing_key))?;
        let mut records: &CheckedStream<R, F> = self;
        let snapshot = crate::snapshot::read_landing_snapshot(
            &mut crate::snapshot::RecordSnapshots::new(&mut records),
            None,
            &landing_key.hash,
            &landing,
        )?;
        Ok((snapshot, landing.state))
    }

    /// Each block of `snapshot` (state `state`) by id, as a read sees it: a removed version as
    /// its stub, one no residue describes left out.
    fn blocks_of(
        &self,
        snapshot: &StateSnapshot,
        state: Hash,
    ) -> Result<BTreeMap<BlockId, Block>, StreamError> {
        let snapshot_key = ObjectKey {
            kind: kinds::SNAPSHOT,
            hash: state,
        };
        let mut blocks: BTreeMap<BlockId, Block> = BTreeMap::new();
        for (id, version) in &snapshot.blocks {
            let Some(block) = self.block(*version)? else {
                continue;
            };
            if block.id != *id {
                return Err(StreamError {
                    code: "E_BAD_RECORD",
                    message: format!(
                        "snapshot {state}: block {id} names version {version}, which is a version of {}",
                        block.id
                    ),
                    fix: "upload the history as its source project exported it".into(),
                    record: None,
                    offset: 0,
                    object: Some(snapshot_key),
                });
            }
            blocks.insert(id.clone(), block);
        }
        Ok(blocks)
    }

    /// Block version `version` as a read sees it: its record, or for a removed version the stub
    /// its residue gives (None when no residue describes it).
    fn block(&self, version: Hash) -> Result<Option<Block>, StreamError> {
        let key = ObjectKey {
            kind: kinds::BLOCK,
            hash: version,
        };
        match self.read(key)? {
            Some(r @ StreamRecord::Present { .. }) => r
                .typed()
                .expect("a present record")
                .map(Some)
                .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(key))),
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
                let apply: RedactionApply = self
                    .typed(apply_key)?
                    .ok_or_else(|| StreamError::unresolved(0, 0, apply_key))?;
                match self.typed::<RedactionResidue>(residue_key)? {
                    Some(RedactionResidue::Block(b)) if b.version == version => {
                        Ok(Some(b.stub(apply.request)))
                    }
                    Some(_) => Err(bad(Reason::InvalidRemovalProof, key)),
                    None => Err(StreamError::unresolved(0, 0, residue_key)),
                }
            }
            Some(StreamRecord::Dropped { residue: None, .. }) => Ok(None),
            None => Err(StreamError::unresolved(0, 0, key)),
        }
    }

    /// The present record `key`, decoded within its bounds; None when the stream does not hold
    /// it present.
    pub fn typed<T: serde::de::DeserializeOwned + 'static>(
        &self,
        key: ObjectKey,
    ) -> Result<Option<T>, StreamError> {
        match self.read(key)?.as_ref().and_then(StreamRecord::typed) {
            Some(r) => r
                .map(Some)
                .map_err(|e| StreamError::from_record(0, 0, &e).with_object(Some(key))),
            None => Ok(None),
        }
    }
}

impl<R: Read + Seek> Indexed<R> {
    /// Masks every key the approvals cover with its first apply's tuple, and records the request
    /// that removed each object the approvals remove or name, the first apply in apply order
    /// first.
    fn mask(&mut self, done: &Complete) -> Result<(), StreamError> {
        for (k, by) in &done.approved {
            if let Some((apply, t)) = by.first() {
                let encoding = match t.residue {
                    Some(r) => {
                        let residue_key = ObjectKey {
                            kind: kinds::REDACTION_RESIDUE,
                            hash: r,
                        };
                        match self
                            .read(residue_key)?
                            .as_ref()
                            .and_then(StreamRecord::typed)
                        {
                            Some(Ok(r)) => crate::redaction::recorded_source_encoding(&r),
                            Some(Err(e)) => {
                                return Err(StreamError::from_record(0, 0, &e)
                                    .with_object(Some(residue_key)));
                            }
                            None => 0,
                        }
                    }
                    None => 0,
                };
                self.masked.insert(*k, (*apply, *t, encoding));
            }
        }
        for r in done.incoming.values() {
            for k in r.objects.keys() {
                self.removed.entry(*k).or_insert(r.request);
            }
            let request_key = ObjectKey {
                kind: kinds::REDACTION,
                hash: r.request,
            };
            let request: Redaction =
                typed(self, request_key)?.ok_or_else(|| missing(request_key))?;
            for (_, v) in &request.manifest.versions {
                self.removed
                    .entry(ObjectKey {
                        kind: kinds::BLOCK,
                        hash: *v,
                    })
                    .or_insert(r.request);
            }
            for b in &request.manifest.blobs {
                self.removed
                    .entry(ObjectKey {
                        kind: kinds::BLOB_MANIFEST,
                        hash: *b,
                    })
                    .or_insert(r.request);
            }
        }
        Ok(())
    }
}

impl<R: Read + Seek, F> ObjectSource for CheckedStream<R, F> {
    fn record(&mut self, key: ObjectKey) -> Result<Option<StreamRecord>, StreamError> {
        self.records.read(key)
    }

    fn snapshot_delta_of(&mut self, landing: &Hash) -> Result<Option<Hash>, StreamError> {
        self.records.delta_of(landing)
    }
}

/// A shared checked stream reads as a record source too: every read is through `&self`.
impl<R: Read + Seek, F> ObjectSource for &CheckedStream<R, F> {
    fn record(&mut self, key: ObjectKey) -> Result<Option<StreamRecord>, StreamError> {
        self.records.read(key)
    }

    fn snapshot_delta_of(&mut self, landing: &Hash) -> Result<Option<Hash>, StreamError> {
        self.records.delta_of(landing)
    }
}

#[cfg(test)]
mod tcw_tests {
    //! The closure walk's early end (D-BPYN8, p-VCW8D; TASK-2324) over a fake union and holder.
    use super::*;
    use rdy_model::{Provenance, Role};

    /// In-memory keys (the union) over held ones, each with its forward links. Counts the link
    /// reads of keys only the holder holds.
    #[derive(Default)]
    struct Fake {
        union: BTreeMap<ObjectKey, Vec<ObjectKey>>,
        held: BTreeMap<ObjectKey, Vec<ObjectKey>>,
        held_reads: u64,
    }

    impl ObjectSource for Fake {
        fn record(&mut self, _: ObjectKey) -> Result<Option<StreamRecord>, StreamError> {
            Ok(None)
        }
    }

    fn refs(keys: &[ObjectKey]) -> Vec<ObjectRef> {
        keys.iter()
            .map(|k| ObjectRef {
                kind: Some(k.kind),
                hash: k.hash,
            })
            .collect()
    }

    impl Records for Fake {
        fn object_source(&mut self) -> &mut dyn ObjectSource {
            self
        }
        fn has(&mut self, k: &ObjectKey) -> Result<bool, StreamError> {
            Ok(self.union.contains_key(k) || self.held.contains_key(k))
        }
        fn links(&mut self, k: ObjectKey) -> Result<Option<Vec<ObjectRef>>, StreamError> {
            if let Some(l) = self.union.get(&k) {
                return Ok(Some(refs(l)));
            }
            self.held_reads += 1;
            Ok(self.held.get(&k).map(|l| refs(l)))
        }
        fn in_memory(&self, k: &ObjectKey) -> bool {
            self.union.contains_key(k)
        }
    }

    fn key(kind: u8, n: u32) -> ObjectKey {
        let mut b = vec![kind];
        b.extend(n.to_le_bytes());
        ObjectKey {
            kind,
            hash: Hash::of(&b),
        }
    }

    fn tag() -> Tag {
        Tag {
            name: "v2".into(),
            landing: key(kinds::LANDING, 1_000_000).hash,
            message: None,
            tagged_by: Provenance {
                actor: "human:t".into(),
                run: None,
                role: Role::Approver,
                at_ms: 1,
            },
        }
    }

    /// `n` held landings, each linking to its snapshot and the landing before, and an upload of
    /// a root TAG, one new landing over the last held one, and its snapshot. Held: 2n records
    /// and 2n - 1 edges; the whole closure: 2n + 3 records and 2n + 2 edges.
    fn history(n: u32) -> (Fake, ObjectKey, Vec<ObjectKey>) {
        let mut f = Fake::default();
        for i in 0..n {
            let mut links = vec![key(kinds::SNAPSHOT, i)];
            if i > 0 {
                links.push(key(kinds::LANDING, i - 1));
            }
            f.held.insert(key(kinds::LANDING, i), links);
            f.held.insert(key(kinds::SNAPSHOT, i), vec![]);
        }
        let root = key(kinds::TAG, 0);
        let new = key(kinds::LANDING, 1_000_000);
        let snap = key(kinds::SNAPSHOT, 1_000_000);
        f.union.insert(root, vec![new]);
        f.union
            .insert(new, vec![snap, key(kinds::LANDING, n.saturating_sub(1))]);
        f.union.insert(snap, vec![]);
        (f, root, vec![root, new, snap])
    }

    fn walk(
        f: &mut Fake,
        root: ObjectKey,
        input: &[ObjectKey],
        records: u64,
        edges: u64,
    ) -> Result<(), StreamError> {
        walk_closure(f, root, Some(&tag()), input, records, edges)
    }

    #[test]
    fn tcw_walk_ends_once_every_upload_key_is_reached() {
        // only new records past a long held history: the walk reads no held record, and the
        // held history is never charged to the walk's bounds (a whole walk would pass both).
        // The holder's own capacity is the take's separate guard (TASK-2340,
        // `take_batch::check_capacity`), which runs whether the walk ends early or not
        let (mut f, root, input) = history(10_000);
        walk(&mut f, root, &input, 4, 3).unwrap();
        assert_eq!(f.held_reads, 0);
        walk(&mut f, root, &input, MAX_RECORDS, MAX_EDGES).unwrap();
        assert_eq!(f.held_reads, 0);
    }

    #[test]
    fn tcw_walk_goes_through_the_holder_for_a_key_only_it_reaches() {
        // an upload key that only the oldest held landing reaches (as a held landing's later
        // attachment is): the walk goes on through the whole holder and accepts it
        let n = 50;
        let (mut f, root, mut input) = history(n);
        let late = key(kinds::SIGNATURE, 7);
        f.union.insert(late, vec![]);
        f.held.get_mut(&key(kinds::LANDING, 0)).unwrap().push(late);
        input.push(late);
        walk(&mut f, root, &input, MAX_RECORDS, MAX_EDGES).unwrap();
        // every held landing down to the oldest is read (a held snapshot, which links to
        // nothing, need not be once the key is reached)
        assert!(f.held_reads >= n as u64, "{}", f.held_reads);
        // and it is charged every record and edge it visits: 2n + 4 records, 2n + 3 edges
        let records = 2 * n as u64 + 4;
        let edges = 2 * n as u64 + 3;
        walk(&mut f, root, &input, records, edges).unwrap();
        let e = walk(&mut f, root, &input, records - 1, edges).unwrap_err();
        assert_eq!(e.message, "stream exceeds 1000000 object records");
        let e = walk(&mut f, root, &input, records, edges - 1).unwrap_err();
        assert_eq!(e.message, "stream exceeds 1000000 graph edges");
    }

    #[test]
    fn tcw_walk_that_cannot_end_early_keeps_bounds_and_refusals() {
        // an upload key outside the closure: the walk visits all of it, as a whole walk does,
        // and refuses the key with today's text; the bounds count the whole closure
        let n = 50;
        let (mut f, root, mut input) = history(n);
        let stray = key(kinds::BLOCK, 3);
        f.union.insert(stray, vec![]);
        input.push(stray);
        let records = 2 * n as u64 + 3;
        let edges = 2 * n as u64 + 2;
        for (r, e) in [(MAX_RECORDS, MAX_EDGES), (records, edges)] {
            f.held_reads = 0;
            let got = walk(&mut f, root, &input, r, e).unwrap_err();
            assert_eq!(
                got.message,
                "stream record 0 at byte 0: object is outside the tag closure"
            );
            assert_eq!(got.object, Some(stray));
            assert_eq!(f.held_reads, 2 * n as u64);
        }
        let got = walk(&mut f, root, &input, records - 1, edges).unwrap_err();
        assert_eq!(got.message, "stream exceeds 1000000 object records");
        let got = walk(&mut f, root, &input, records, edges - 1).unwrap_err();
        assert_eq!(got.message, "stream exceeds 1000000 graph edges");
    }
}
