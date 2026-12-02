//! A prepared hub move read as an overlay (D-ZNZZK "The reads"). [`MoveOverlay`] holds what
//! [`crate::hub_canon::PreparedMove`] would write, in memory: its frames by log place and by
//! object id, with the batch's marker after them; its ref changes; its index delta, with the
//! position keys the write sets; and the live end it sits on. [`StoreReader::with_overlay`]
//! gives a reader that reads the store as it will be once the move is applied: every index
//! query, ref read and object read looks in the overlay first, then in the live store, and a
//! log place past the live end reads the overlay's frames. Nothing is written.
//!
//! [`StoreReader::with_overlay`]: crate::StoreReader::with_overlay
use crate::error::StoreError;
use crate::hub_canon::PreparedMove;
use crate::index::{IndexDelta, IndexOverlay};
use crate::kinds::{self, BatchCommit};
use crate::segment::{FrameView, HEADER, Holes, Location};
use rdy_model::Hash;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, Mutex};

/// One frame of the move: its raw kind, its hash and its payload, and the place after it.
#[derive(Debug)]
struct Frame {
    kind: u8,
    hash: Hash,
    payload: Vec<u8>,
    next: Location,
}

/// A prepared move a reader reads as if it were applied ([`MoveOverlay::of`]). It is built
/// only from a move that writes, carries no removal and was staged
/// ([`PreparedMove::overlay_ready`]), and it reads only over the index it was prepared on
/// ([`MoveOverlay::checked_at`]).
pub struct MoveOverlay {
    /// The live `indexed_upto` the move was prepared at: its frames follow it.
    checked_at: Location,
    /// The log end after the move: past its last frame and its batch's marker.
    end: Location,
    /// The move's frames, the marker last, by log place.
    frames: BTreeMap<Location, Frame>,
    /// The place of each object the move writes, by id (its first frame of that hash).
    ids: HashMap<Hash, Location>,
    refs: Vec<(String, Vec<u8>)>,
    index: Arc<IndexOverlay>,
    /// The payload bytes of the frames, and the key and value bytes of the delta's rows.
    bytes: usize,
    /// The block maps and view sets its readers read: their own, never the store's, so nothing
    /// read under the overlay reaches a reader of another state.
    pub(crate) maps: crate::snapshot::MapCache,
    pub(crate) sets: Mutex<HashMap<String, crate::store::CachedSet>>,
}

impl std::fmt::Debug for MoveOverlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoveOverlay")
            .field("checked_at", &self.checked_at)
            .field("end", &self.end)
            .field("frames", &self.frames.len())
            .field("refs", &self.refs.len())
            .field("rows", &self.row_count())
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl MoveOverlay {
    /// The overlay of `prepared`: its frames at their places, the marker its batch ends with,
    /// its refs and its index delta. A move that is not [`PreparedMove::overlay_ready`] (it
    /// carries a removal, writes nothing, or its index moved while it was prepared) has none,
    /// and is refused.
    pub fn of(prepared: &PreparedMove) -> Result<MoveOverlay, StoreError> {
        let delta = match prepared.delta() {
            Some(d) if prepared.overlay_ready() => d,
            _ => {
                return Err(StoreError::Refused(
                    "a prepared move that carries a removal, writes nothing or was not staged has no overlay"
                        .into(),
                ));
            }
        };
        let checked_at = prepared.checked_at();
        let mut frames = BTreeMap::new();
        let mut ids = HashMap::new();
        let mut hashes = vec![];
        let mut bytes = 0usize;
        let mut end = checked_at;
        for f in prepared.frames() {
            let at = f.at().ok_or_else(|| {
                StoreError::Db("a prepared frame of an overlay has no log place".into())
            })?;
            let next = after(at, f.bytes().len());
            ids.entry(f.hash()).or_insert(at);
            hashes.push(f.hash());
            bytes = bytes.saturating_add(f.bytes().len());
            frames.insert(
                at,
                Frame {
                    kind: f.kind(),
                    hash: f.hash(),
                    payload: f.bytes().to_vec(),
                    next,
                },
            );
            end = next;
        }
        let first = frames.keys().next().copied();
        if let Some(start) = first {
            // the batch's marker, as `SegmentLog::append_batch` writes it after the frames
            let marker = BatchCommit {
                start,
                frames: hashes.len() as u32,
                digest: kinds::batch_digest(&hashes),
            };
            let payload = postcard::to_allocvec(&marker)
                .map_err(|e| StoreError::Db(format!("a batch marker does not encode: {e}")))?;
            let next = after(end, payload.len());
            frames.insert(
                end,
                Frame {
                    kind: kinds::BATCH_COMMIT,
                    hash: Hash::of(&payload),
                    payload,
                    next,
                },
            );
            end = next;
        }
        for t in delta.tables() {
            for (k, v) in delta.sets(t) {
                bytes = bytes.saturating_add(k.len() + v.len());
            }
            for k in delta.removes(t) {
                bytes = bytes.saturating_add(k.len());
            }
        }
        let upto = first.map(|_| end);
        Ok(MoveOverlay {
            checked_at,
            end,
            frames,
            ids,
            refs: prepared.refs().to_vec(),
            index: Arc::new(IndexOverlay::new(delta.clone(), checked_at, upto)),
            bytes,
            maps: crate::snapshot::MapCache::default(),
            sets: Mutex::new(HashMap::new()),
        })
    }

    /// The live `indexed_upto` it was prepared at: a reader reads it only while its index is
    /// there.
    pub fn checked_at(&self) -> Location {
        self.checked_at
    }

    /// The log end once the move is applied.
    pub fn end(&self) -> Location {
        self.end
    }

    /// The refs the move sets, by name and value, in the order it writes them.
    pub fn refs(&self) -> &[(String, Vec<u8>)] {
        &self.refs
    }

    /// The index rows the move changes.
    pub fn delta(&self) -> &IndexDelta {
        self.index.delta()
    }

    /// How many index rows the overlay sets and removes ([`IndexDelta::row_count`]).
    pub fn row_count(&self) -> usize {
        self.delta().row_count()
    }

    /// How many bytes the overlay holds: its frames' payloads and its rows' keys and values.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// The raw kind and payload of the move's object `id`, if the move writes it.
    pub fn object(&self, id: &Hash) -> Option<(u8, &[u8])> {
        let f = &self.frames[self.ids.get(id)?];
        Some((f.kind, &f.payload))
    }

    /// The index overlay its readers' index reads under.
    pub(crate) fn index(&self) -> &Arc<IndexOverlay> {
        &self.index
    }

    /// Whether log place `loc` is past the live end, where only the overlay's frames are.
    pub(crate) fn holds(&self, loc: Location) -> bool {
        loc >= self.checked_at
    }

    /// The frame at `loc` past the live end: its raw kind, hash and payload.
    pub(crate) fn read_hashed(&self, loc: Location) -> io::Result<(u8, Hash, Vec<u8>)> {
        let f = self.frame(loc)?;
        Ok((f.kind, f.hash, f.payload.clone()))
    }

    /// The header of the frame at `loc` past the live end (payload length, kind, hash); none
    /// when no frame starts there.
    pub(crate) fn header(&self, loc: Location) -> Option<(u32, u8, Hash)> {
        self.frames
            .get(&loc)
            .map(|f| (f.payload.len() as u32, f.kind, f.hash))
    }

    fn frame(&self, loc: Location) -> io::Result<&Frame> {
        self.frames.get(&loc).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "no frame of the move overlay at segment {} offset {}",
                    loc.segment, loc.offset
                ),
            )
        })
    }

    /// Calls `f` for every frame of the overlay in `[from, upto)`, `from` past the live end, as
    /// `SegmentReader::for_each_view_from` calls it for the log: a `from` inside a frame, or an
    /// `upto` past the overlay's end or inside a frame, is `InvalidData`.
    pub(crate) fn walk<E: From<io::Error>>(
        &self,
        from: Location,
        upto: Location,
        mut f: impl FnMut(Location, FrameView<'_>, Location) -> Result<(), E>,
    ) -> Result<(), E> {
        if from >= upto {
            return Ok(());
        }
        let bad = |what: &str, at: Location| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{what} of the move overlay at segment {} offset {}",
                    at.segment, at.offset
                ),
            )
        };
        if upto > self.end {
            return Err(bad("a walk past the end", upto).into());
        }
        if from > self.checked_at && !self.frames.contains_key(&from) {
            return Err(bad("no frame starts", from).into());
        }
        for (at, fr) in self.frames.range(from..upto) {
            if fr.next > upto {
                return Err(bad("a frame crosses the walk's end", *at).into());
            }
            let view = FrameView {
                kind: fr.kind,
                hash: fr.hash,
                len: fr.payload.len() as u32,
                payload: Some(&fr.payload),
            };
            f(*at, view, fr.next)?;
        }
        Ok(())
    }
}

/// The place after a frame of `len` payload bytes at `at`.
fn after(at: Location, len: usize) -> Location {
    Location {
        segment: at.segment,
        offset: at.offset + HEADER + len as u64,
    }
}

/// A walk of the log under an overlay ([`crate::StoreReader::segments`]): the live log up to
/// the overlay's base, then its frames. `holes` apply to the live part only (the overlay holds
/// no removed frame).
pub(crate) fn walk_view<E: From<io::Error>>(
    live: &crate::SegmentReader,
    overlay: &MoveOverlay,
    from: Location,
    upto: Location,
    holes: &Holes,
    mut f: impl FnMut(Location, FrameView<'_>, Location) -> Result<(), E>,
) -> Result<(), E> {
    let base = overlay.checked_at;
    if from < base {
        live.for_each_view_from(from, upto.min(base), holes, &mut f)?;
    }
    if upto > base {
        overlay.walk(from.max(base), upto, f)?;
    }
    Ok(())
}
