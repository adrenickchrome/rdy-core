//! A hub's canon and view moves through the adapter (D-DZDB7, D-R80JP, D-47HVF, D-4XHPH,
//! D-4E32E, D-WDKWQ, D-ZNZZK).
//!
//! A hub takes a push in two steps, as the publication take does:
//!
//! 1. It checks the push's batch files on one snapshot ([`Snapshot::check_quarantine`]), or
//!    names a head the holder already stores ([`Snapshot::check_stored_head`]). The result is a
//!    [`CheckedQuarantine`], bound to that snapshot. It is no raw store handle: it holds the
//!    checked objects and their facts ([`QuarantineFacts`]): the repo, the purpose, the pushed
//!    head, the pushed view and its root, the objects, and the minimum rdy before and after a
//!    move (D-4XHPH). [`Snapshot::canon_chain`] reads the chain facts ([`ChainFacts`]) on the
//!    same snapshot, and [`Snapshot::check_pushed_landing`] checks each pushed landing
//!    (D-0WWYR). No such call writes to the holder.
//! 2. It chooses a move ([`CanonMove`]) and the tip or head it expects, and calls
//!    [`StoreHandle::move_canon`]. Under the store's one writer, core checks that no removal
//!    has run since the snapshot, checks the objects again when the store moved since, compares
//!    the expected tip or head, checks the move's chain rule and writes the objects and the
//!    move's refs in one batch. A compare that fails is [`Moved::Behind`] with the tip or head
//!    it found: nothing is written and it is no error. A chain rule that fails is `E_BAD_INPUT`
//!    with D-47HVF's reason. No call writes without that compare.
//!
//! The batch files stay the hub's: core reads them and never unlinks them. The hub chooses the
//! move; core checks the move it is given and never chooses between them. The view reads
//! ([`Snapshot::view_heads`], [`Snapshot::view_head`]) give the heads the snapshot captured
//! with its other refs: a later move never changes them, and a holder rebases no view.
//!
//! The four pushed reads, [`Snapshot::check_pushed_landing`], [`Snapshot::pushed_tags`],
//! [`Snapshot::pushed_landings`] and [`Snapshot::pushed_check_context`], read the holder as it
//! will be once the push has moved in, before the hub's move (D-ZNZZK "The reads"). They read
//! the live holder of the snapshot under an in-memory overlay of the push's move
//! ([`CheckedQuarantine::overlay`]): core prepares the move that the snapshot's canon makes of
//! the push (a seed, an extend or a force) with no write, and a reader looks in the overlay
//! first and then in the live store. The overlay is built once per checked quarantine and kept
//! with it; its size follows the push, not the store, and the check writes nothing.
//!
//! Two cases read a scratch holder instead, a load of the snapshot's published state with the
//! push moved in:
//!
//! - A push that carries a removal. It has no overlay, because its move judges the removal over
//!   the log it writes (O3).
//! - A holder that moved after the check's snapshot, whether before the first pushed read,
//!   between two reads or under one. The overlay lies over the live holder, which is then no
//!   longer where the push's check found it.
//!
//! The scratch is made at the first read that needs it and kept with the quarantine, in a
//! private `rdy-landing-check-*` directory under the directory [`StoreHandle::set_check_dir`]
//! names (the system's temporary directory by default), removed when the quarantine drops. The
//! scratch path is also the overlay's test oracle for one release
//! ([`CheckedQuarantine::scratch_reads_for_test`]).

use crate::store::{Snapshot, StoreHandle, snapshot_of};
use rdy_engine::engine::with_writer_result;
use rdy_engine::stream_error::to_rdy;
use rdy_engine::stream_take::{move_error, move_tag_choice};
use rdy_engine::{E_BAD_INPUT, E_INTERNAL, E_IO, RdyError, ReadState};
use rdy_model::{Hash, LandingRecord, RepoId, Tag};
use rdy_store::format::{FEATURE_HUB_CANON, StoreFeatures, registered_features};
use rdy_store::hub_canon::{MoveBatch, MoveFacts};
use rdy_store::kinds;
use rdy_store::object_refs::ObjectKey;
use rdy_store::overlay_reader::MoveOverlay;
use rdy_store::stream_error::{Reason, StreamError};
use rdy_store::sync_stream::{
    self, MAX_BATCH_FILES, MAX_HISTORY_DEPTH, StreamHeader, StreamPurpose, StreamRecord,
};
use rdy_store::view::ViewOp;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub use rdy_engine::stream_check::{CheckedBatchFile, check_batch_file};
pub use rdy_store::format::RdyVersion;
pub use rdy_store::hub_canon::{CanonMove, Moved};
pub use rdy_store::view::Owner;

/// The view a view push names: its name and the root of its chain, the first op, which guards
/// the name on the hub (D-4E32E).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushedView {
    pub name: String,
    pub root: Hash,
}

/// What a checked quarantine holds, read before the hub's verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantineFacts {
    /// The repo of the push: the holder's.
    pub repo_id: RepoId,
    /// `canon_history` for a landing head, `view_history` for a view op head.
    pub purpose: StreamPurpose,
    /// The head the push names.
    pub head: Hash,
    /// For a view head, the view and its root.
    pub view: Option<PushedView>,
    /// The distinct keys of the push's objects, sorted. Empty for a stored head.
    pub objects: Vec<ObjectKey>,
    /// The holder's minimum rdy on the snapshot (D-4XHPH).
    pub min_rdy_before: Option<RdyVersion>,
    /// The holder's minimum rdy after a move of this push: the features its objects need and
    /// `hub_canon`, which every move lists, merged into the snapshot's features.
    pub min_rdy_after: Option<RdyVersion>,
}

/// A push checked on one snapshot (see the module docs). Built only by
/// [`Snapshot::check_quarantine`] and [`Snapshot::check_stored_head`]; used by
/// [`Snapshot::canon_chain`] on that snapshot and by [`StoreHandle::move_canon`].
pub struct CheckedQuarantine {
    state: Arc<ReadState>,
    batch: Arc<MoveBatch>,
    /// The pushed landings by hash, with their `prev`, for the chain facts.
    landings: BTreeMap<Hash, Option<Hash>>,
    facts: QuarantineFacts,
    /// The move overlay of the pushed reads ([`CheckedQuarantine::overlay`]), prepared at the
    /// first read and kept with the quarantine.
    overlay: Mutex<Option<Arc<MoveOverlay>>>,
    /// The live holder's snapshot under that overlay, built at the first read and kept.
    overlaid: Mutex<Option<Arc<Snapshot>>>,
    /// The scratch holder of the pushed reads of a push that carries a removal (and of the
    /// oracle), made at the first such read and kept with the quarantine.
    scratch: Mutex<Option<Arc<Scratch>>>,
    /// How many [`CheckedQuarantine::scratch_reads_for_test`] runs are on.
    oracle: AtomicUsize,
}

impl std::fmt::Debug for CheckedQuarantine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckedQuarantine")
            .field("facts", &self.facts)
            .finish_non_exhaustive()
    }
}

impl CheckedQuarantine {
    /// The facts the hub reads before its verdict.
    pub fn facts(&self) -> &QuarantineFacts {
        &self.facts
    }

    /// Whether `snap` is the snapshot this quarantine was checked on.
    pub(crate) fn bound_to(&self, snap: &Snapshot) -> bool {
        Arc::ptr_eq(&self.state, snap.shared_state())
    }

    /// `E_BAD_INPUT` unless `snap` is the snapshot this quarantine was checked on: the refusal
    /// of every read of a checked push.
    pub(crate) fn ensure_bound(&self, snap: &Snapshot) -> Result<(), RdyError> {
        if self.bound_to(snap) {
            return Ok(());
        }
        Err(RdyError::new(
            E_BAD_INPUT,
            "the checked quarantine is bound to another snapshot",
            "check the landing on the snapshot that checked the push",
        ))
    }

    /// Whether the push's own records hold landing `landing`.
    pub(crate) fn pushes(&self, landing: &Hash) -> bool {
        self.landings.contains_key(landing)
    }

    /// The landing head of a check of a stored head ([`Snapshot::check_stored_head`]): a canon
    /// quarantine whose push holds no landing of its own. None for a view head or a pushed
    /// chain.
    pub(crate) fn stored_head(&self) -> Option<Hash> {
        (self.landings.is_empty() && self.facts.purpose == StreamPurpose::CanonHistory)
            .then_some(self.facts.head)
    }

    /// The overlay of this push's move over the live holder of `snap`, its snapshot (D-ZNZZK
    /// "The reads"): the move [`StoreHandle::move_canon`] would make of it as the snapshot's
    /// canon finds it (a seed when there is no canon, an extend when the pushed chain holds the
    /// tip, else a force), prepared with no write ([`rdy_store::StoreReader::prepare_move_with`])
    /// at the first call and kept with the quarantine. None for a push that carries a removal
    /// (O3), and none while the live holder is not where the snapshot found it (it moved since
    /// the snapshot, or since the overlay was prepared): the pushed reads then read the scratch
    /// holder. A chain rule or a tag rule that refuses the move is its error, as the move's.
    /// `snap` must be the snapshot that checked the push (`E_BAD_INPUT` otherwise).
    #[doc(hidden)]
    pub fn overlay(&self, snap: &Snapshot) -> Result<Option<Arc<MoveOverlay>>, RdyError> {
        self.ensure_bound(snap)?;
        if self.batch.carries_removal() {
            return Ok(None);
        }
        let reader = snap.read_state().reader();
        let live = reader.indexed_upto()?;
        let mut slot = self.overlay.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            if live != snap.read_state().seq() {
                return Ok(None);
            }
            let prepared = reader
                .prepare_move_with(
                    &self.batch,
                    &move_kind(snap, self)?,
                    snap.canon(),
                    rdy_engine::now_ms(),
                    move_tag_choice,
                )
                .map_err(move_error)?;
            if !prepared.overlay_ready() {
                return Ok(None);
            }
            *slot = Some(Arc::new(MoveOverlay::of(&prepared)?));
        }
        Ok(slot.as_ref().filter(|o| o.checked_at() == live).cloned())
    }

    /// The snapshot of the live holder of `snap` under this push's [`overlay`]: the holder as
    /// it will be once the push has moved in. Built at the first call and kept. None when there
    /// is no overlay, or while [`scratch_reads_for_test`] runs.
    ///
    /// [`overlay`]: CheckedQuarantine::overlay
    /// [`scratch_reads_for_test`]: CheckedQuarantine::scratch_reads_for_test
    fn overlaid(&self, snap: &Snapshot) -> Result<Option<Arc<Snapshot>>, RdyError> {
        if self.oracle.load(Ordering::SeqCst) > 0 {
            return Ok(None);
        }
        let Some(overlay) = self.overlay(snap)? else {
            return Ok(None);
        };
        let mut slot = self.overlaid.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(view) = slot.as_ref() {
            return Ok(Some(Arc::clone(view)));
        }
        let state = snap.read_state();
        let reader = match state.reader().with_overlay(overlay) {
            Ok(r) => r,
            // the live holder moved since the overlay was read
            Err(_) if !self.overlay_current(snap)? => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let view = Arc::new(snapshot_of(Arc::new(state.over(reader)?))?);
        *slot = Some(Arc::clone(&view));
        Ok(Some(view))
    }

    /// Whether the live holder of `snap` is still where this push's overlay was prepared.
    fn overlay_current(&self, snap: &Snapshot) -> Result<bool, RdyError> {
        let live = snap.read_state().reader().indexed_upto()?;
        let slot = self.overlay.lock().unwrap_or_else(|e| e.into_inner());
        Ok(slot.as_ref().is_some_and(|o| o.checked_at() == live))
    }

    /// `read` of the holder of `snap` as it will be once this push has moved in: the snapshot
    /// of the live holder under the push's overlay ([`CheckedQuarantine::overlay`]). A push
    /// with no overlay, and a read that fails because the live holder moved under it, read the
    /// scratch holder ([`Scratch`]). `snap` must be the snapshot that checked the push.
    pub(crate) fn read_pushed<T>(
        &self,
        snap: &Snapshot,
        read: impl Fn(&Snapshot) -> Result<T, RdyError>,
    ) -> Result<T, RdyError> {
        if let Some(view) = self.overlaid(snap)? {
            match read(&view) {
                // the holder moved under the read: the scratch reads the snapshot's holder
                Err(_) if !self.overlay_current(snap)? => {}
                out => return out,
            }
        }
        read(self.scratch(snap)?.snapshot())
    }

    /// Test hook, the oracle of the overlay reads for one release (D-ZNZZK "Tests"): runs
    /// `read` with every pushed read of this quarantine on the old path, the scratch holder,
    /// as a push that carries a removal reads. No product path reaches it.
    #[doc(hidden)]
    pub fn scratch_reads_for_test<T>(&self, read: impl FnOnce() -> T) -> T {
        /// Ends the oracle's run, a panic included.
        struct Back<'a>(&'a AtomicUsize);
        impl Drop for Back<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.oracle.fetch_add(1, Ordering::SeqCst);
        let _back = Back(&self.oracle);
        read()
    }

    /// The scratch holder of this quarantine on `snap`, its snapshot: made at the first call
    /// ([`Scratch::make`]) and kept.
    pub(crate) fn scratch(&self, snap: &Snapshot) -> Result<Arc<Scratch>, RdyError> {
        let mut slot = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = slot.as_ref() {
            return Ok(Arc::clone(s));
        }
        let s = Arc::new(Scratch::make(snap, self)?);
        *slot = Some(Arc::clone(&s));
        Ok(s)
    }
}

/// A holder in a private directory that holds what the snapshot's holder held, and the push of
/// a checked quarantine: the pushed reads of a push that carries a removal, of a holder that
/// moved since the snapshot, and of the oracle read here (see the module docs). It is a dump of
/// the snapshot's published state, loaded as a holder: every record the holder held at the
/// snapshot, through canon, a tag, a `held/` chain or a view, at the same log place. Then the
/// quarantine's own checked records are moved in through the store's move, as on the holder,
/// so the holder itself stores nothing before the hub's move. The directory is removed
/// when the scratch drops: the snapshot goes first, then the handle closes, then the directory
/// guard (the last field) removes the tree.
pub(crate) struct Scratch {
    handle: Option<StoreHandle>,
    snap: Option<Snapshot>,
    /// The random, private directory; declared last so that it drops after the explicit `Drop`
    /// has closed the holder.
    dir: tempfile::TempDir,
}

impl Scratch {
    /// The scratch of `checked`, a push checked on `snap`. The push moves in as an extend when
    /// its chain holds the snapshot's canon tip, as the seed when there is no canon, and else as
    /// a force. The records are the ones the quarantine checked: the batch files are not read
    /// again.
    fn make(snap: &Snapshot, checked: &CheckedQuarantine) -> Result<Scratch, RdyError> {
        let mut out = Scratch::empty(private_scratch_dir(&snap.check_dir(), harden)?);
        out.copy_of(snap)?;
        out.move_in(snap, checked)?;
        Ok(out)
    }

    /// A scratch with no holder yet, in `dir`.
    fn empty(dir: tempfile::TempDir) -> Scratch {
        Scratch {
            handle: None,
            snap: None,
            dir,
        }
    }

    /// Makes the holder: a dump of `snap`'s published state, loaded below the scratch directory.
    /// The dump is removed once loaded.
    fn copy_of(&mut self, snap: &Snapshot) -> Result<(), RdyError> {
        let dump = self.dir.path().join("holder.rdydump");
        snap.read_state().dump(&dump)?;
        let root = self.dir.path().join("holder");
        rdy_engine::load::load(&dump, &root)?;
        std::fs::remove_file(&dump).map_err(io)?;
        self.handle = Some(StoreHandle::open_holder(&root)?);
        Ok(())
    }

    /// Moves the checked push into the holder and takes the snapshot.
    fn move_in(&mut self, snap: &Snapshot, checked: &CheckedQuarantine) -> Result<(), RdyError> {
        let h = self
            .handle
            .as_ref()
            .expect("a copied scratch has its holder");
        let tip = snap.canon();
        let mv = move_kind(snap, checked)?;
        match h.move_batch(None, Arc::clone(&checked.batch), mv, tip)? {
            Moved::Moved { .. } => {}
            Moved::Behind { tip } => {
                return Err(RdyError::new(
                    E_INTERNAL,
                    format!("the scratch holder of a landing check moved to {tip:?}"),
                    "report this as a bug in rdy",
                ));
            }
        }
        self.snap = Some(h.snapshot()?);
        Ok(())
    }

    /// The scratch holder's snapshot, with the push taken.
    pub(crate) fn snapshot(&self) -> &Snapshot {
        self.snap.as_ref().expect("a made scratch has its snapshot")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // the snapshot, then the handle; the directory guard drops after this body
        self.snap = None;
        if let Some(h) = self.handle.take() {
            let _ = h.close();
        }
    }
}

/// The move a pushed read reads `checked` in by, over `snap`'s canon: the seed when there is
/// no canon, an extend when the pushed chain holds the tip, and else a force (never a hold).
fn move_kind(snap: &Snapshot, checked: &CheckedQuarantine) -> Result<CanonMove, RdyError> {
    Ok(match snap.canon() {
        None => CanonMove::Seed,
        Some(_) if snap.canon_chain(checked)?.holds_expected => CanonMove::Extend,
        Some(_) => CanonMove::Force,
    })
}

/// Hardens `path` as a private directory: the platform call of `rdy_store::pio`.
fn harden(path: &Path) -> std::io::Result<()> {
    rdy_store::pio::make_private_dir(path)
}

/// A new random directory `rdy-landing-check-*` for a scratch holder, under `parent` (the
/// directory [`StoreHandle::set_check_dir`] names, else the system's temporary directory), made
/// private (through `harden`) and checked private before anything is written into it. A
/// failure removes the still-empty directory.
fn private_scratch_dir(
    parent: &Path,
    harden: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<tempfile::TempDir, RdyError> {
    let dir = tempfile::Builder::new()
        .prefix("rdy-landing-check-")
        .tempdir_in(parent)
        .map_err(io)?;
    let not_private = || {
        RdyError::new(
            E_IO,
            "the landing-check scratch directory is not private",
            "check the temporary directory permissions and try again",
        )
    };
    harden(dir.path()).map_err(|_| not_private())?;
    let open = rdy_store::pio::open_dir(dir.path()).map_err(|_| not_private())?;
    match rdy_store::pio::privacy(&open) {
        Ok(p) if p.mine && p.private => Ok(dir),
        _ => Err(not_private()),
    }
}

/// The chain facts of a pushed landing head over the snapshot's canon (ruling 2026-11-15). A
/// landing reads as landed here when canon's chain holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainFacts {
    /// The snapshot's canon tip; None before the seed.
    pub head: Option<Hash>,
    /// The landings that canon's chain would gain if the pushed head became the tip, oldest
    /// first.
    pub entered: Vec<Hash>,
    /// Whether the pushed chain holds `head`. False when there is no canon.
    pub holds_expected: bool,
    /// The landings that canon's chain would lose under a force, oldest first.
    pub replaced: Vec<Hash>,
}

/// One view head as the snapshot captured it (D-4E32E): the view's name, the root of its chain,
/// the head op, the base landing, the size of the included set, the owner and the pin of this
/// store (a holder's heads have neither), whether the view is closed, and its last write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewRead {
    pub name: String,
    pub root: Hash,
    pub head: Hash,
    pub base: Option<Hash>,
    pub len: u64,
    pub owner: Option<Owner>,
    pub pinned: bool,
    pub closed: bool,
    pub last_write_ms: i64,
}

/// `E_BAD_INPUT`: a checked quarantine read on another snapshot than the one that checked it.
fn other_snapshot() -> RdyError {
    RdyError::new(
        E_BAD_INPUT,
        "the checked quarantine is bound to another snapshot",
        "read its chain facts on the snapshot that checked it",
    )
}

/// `E_BAD_INPUT`: a checked quarantine of another store.
fn other_store() -> RdyError {
    RdyError::new(
        E_BAD_INPUT,
        "the checked quarantine belongs to another store",
        "check the batch files on a snapshot of this store",
    )
}

fn io(e: std::io::Error) -> RdyError {
    RdyError::new(
        E_IO,
        format!("stream input: {e}"),
        "check that the stream file can be read",
    )
}

/// The header rules of one checked file `b` of a push for the holder of `repo`, in their order:
/// its repo, a canon or view history's purpose, and the header of the push's first file
/// (`first`, set by the first file).
fn admit(
    first: &mut Option<StreamHeader>,
    b: &CheckedBatchFile,
    repo: RepoId,
) -> Result<(), RdyError> {
    b.ensure_repo(repo)?;
    let header = &b.report().header;
    if !matches!(
        header.purpose,
        StreamPurpose::CanonHistory | StreamPurpose::ViewHistory
    ) {
        return Err(to_rdy(StreamError::purpose_for(
            None,
            0,
            header.purpose.byte(),
            StreamPurpose::CanonHistory.name(),
        )));
    }
    match first {
        None => *first = Some(header.clone()),
        Some(h) => {
            if (h.repo_id, h.purpose, h.tag, &h.features)
                != (header.repo_id, header.purpose, header.tag, &header.features)
            {
                return Err(to_rdy(StreamError::bad_record(
                    0,
                    sync_stream::MAGIC.len() as u64 + 4,
                    Reason::BatchHeaderDiffers,
                )));
            }
        }
    }
    Ok(())
}

/// A push read: its header, its present records as (kind, bytes), the keys of its records,
/// present or dropped, and whether it carries a removal (a dropped record or a removal record).
type PushRead = (StreamHeader, Vec<(u8, Vec<u8>)>, Vec<ObjectKey>, bool);

/// The checked header and present records of the push `batches` for the holder of `repo`: each
/// file passed core's batch check (its [`CheckedBatchFile`]) for the holder's repo, the headers
/// agree, and every record is a canon or view history's present object. Repeated records are
/// one. Each file's bytes are read again before any of them is used, and must be the exact bytes
/// its check read (`sync_stream::read_checked`): framing, payload hashes, raw encodings, the
/// header, dropped records, the trailer and the end of the file; a changed file is `input changed
/// during take`, and a malformed one keeps its own framing error. No record is decoded again.
fn read_push(batches: &[CheckedBatchFile], repo: RepoId) -> Result<PushRead, RdyError> {
    if batches.is_empty() {
        return Err(to_rdy(StreamError::bad_record(0, 0, Reason::NoBatchFiles)));
    }
    if batches.len() > MAX_BATCH_FILES {
        return Err(to_rdy(StreamError::limit(
            None,
            0,
            sync_stream::LIMIT_BATCH_FILES,
        )));
    }
    let mut first: Option<StreamHeader> = None;
    let mut records: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut keys: BTreeSet<ObjectKey> = BTreeSet::new();
    let mut removal = false;
    for b in batches {
        admit(&mut first, b, repo)?;
        // the file passed its check: read its exact bytes again, with no typed decode
        let mut f = b.file().try_clone().map_err(io)?;
        f.seek(SeekFrom::Start(0)).map_err(io)?;
        sync_stream::read_checked(BufReader::new(&mut f), b.store_checked(), |_, _, r, _| {
            let key = r.key();
            let raw = r.raw_kind();
            match r {
                StreamRecord::Present { payload, .. } => {
                    if keys.insert(key) {
                        if records.len() as u64 >= sync_stream::MAX_RECORDS {
                            return Err(StreamError::limit(
                                None,
                                0,
                                rdy_store::stream_error::LIMIT_OBJECT_RECORDS,
                            ));
                        }
                        records.push((raw, payload));
                    }
                }
                StreamRecord::Dropped { .. } => {
                    keys.insert(key);
                    removal = true;
                }
            }
            Ok(())
        })
        .map_err(to_rdy)?;
    }
    removal |= keys.iter().any(|k| {
        matches!(
            k.kind,
            kinds::REDACTION | kinds::REDACTION_RESIDUE | kinds::REDACTION_APPLY
        )
    });
    let header = first.expect("at least one batch file");
    Ok((header, records, keys.into_iter().collect(), removal))
}

impl Snapshot {
    /// Checks the push `batches` (one canon or view history of format 4, in one or more files of
    /// one header) as one move batch over this snapshot's store, a holder (see the module docs).
    /// Each file passes core's batch check for the holder's repo (`E_REPO_MISMATCH` otherwise);
    /// the files name one header (`batch header differs`); a dropped record is refused; every
    /// object's links resolve in the push or the holder; and each pushed landing has its one
    /// snapshot delta. A head that is a landing keeps the chain rules over each landing of its
    /// chain that is not on canon (E_BAD_RECORD). The handles are cloned and read from their
    /// start; the files stay the caller's. Nothing is written.
    pub fn check_quarantine(&self, batches: &[File]) -> Result<CheckedQuarantine, RdyError> {
        self.read_state().ensure_current_epoch()?;
        let repo = self.identity().repo_id;
        if batches.len() > MAX_BATCH_FILES {
            return Err(to_rdy(StreamError::limit(
                None,
                0,
                sync_stream::LIMIT_BATCH_FILES,
            )));
        }
        // a file with no check of its own (a put of another process, a resumed push) is checked
        // once here
        // each file's header rules right after its check, as before any other file is checked
        let mut checked = Vec::with_capacity(batches.len());
        let mut first = None;
        for f in batches {
            let b = check_batch_file(f.try_clone().map_err(io)?, Some(repo), |_, _, _| {})?;
            admit(&mut first, &b, repo)?;
            checked.push(b);
        }
        self.check_quarantine_checked(&checked)
    }

    /// [`Snapshot::check_quarantine`] of batch files that core's batch check passed when the
    /// hub received them ([`check_batch_file`], one [`CheckedBatchFile`] per put): no file is
    /// checked again. Each file's bytes are read again first and must be the exact bytes its
    /// check read; a changed file is `input changed during take` (E_BAD_RECORD), and a malformed
    /// one keeps its own framing error. A batch of another repo than the holder's is
    /// `E_REPO_MISMATCH`. Each check's result then stands for its file's records: their links,
    /// their features and their index link counts. Every check of the push over the holder, the
    /// headers, the purpose, the links of every object over the push and the holder, each
    /// landing's one delta, the snapshot chains, removals and the head, are
    /// [`Snapshot::check_quarantine`]'s, as is the result. Nothing is written.
    pub fn check_quarantine_checked(
        &self,
        batches: &[CheckedBatchFile],
    ) -> Result<CheckedQuarantine, RdyError> {
        let read = self.read_state();
        read.ensure_current_epoch()?;
        let repo = self.identity().repo_id;
        let (header, records, objects, removal) = read_push(batches, repo)?;
        // the features the records use, as each check found them
        let mut need: Vec<rdy_store::format::StoreFeature> = Vec::new();
        for b in batches {
            need.extend(b.report().record_features.features.iter().cloned());
        }
        let mut landings = BTreeMap::new();
        let mut ops: BTreeMap<Hash, ViewOp> = BTreeMap::new();
        for (raw, payload) in &records {
            let kind = rdy_store::codec::logical_kind(*raw);
            let hash = Hash::of(payload);
            if kind == kinds::LANDING {
                let l: LandingRecord = rdy_store::codec::decode_record(*raw, payload)?;
                landings.insert(hash, l.prev);
            } else if kind == kinds::VIEW_OP {
                let op: ViewOp = rdy_store::codec::decode_record(*raw, payload)?;
                ops.insert(hash, op);
            }
        }
        let batch = if removal {
            // a history that carries a removal: its proofs, the stale-content rule and its
            // closure are the take's checks, which the move runs over the holder under the
            // writer (`Store::move_canon_with`), on its own handles of the files
            let mut files = Vec::with_capacity(batches.len());
            for b in batches {
                files.push(b.file().try_clone().map_err(io)?);
            }
            read.reader()
                .check_history_move_batch(records, header.tag, files, header.purpose)?
        } else {
            let checked: Vec<&sync_stream::CheckedBatch> = batches
                .iter()
                .map(CheckedBatchFile::store_checked)
                .collect();
            read.reader()
                .check_move_batch_checked(records, header.tag, MoveFacts::of(&checked))?
        };
        self.checked(batch, header.purpose, landings, &ops, objects, need)
    }

    /// A checked quarantine with no new batch: the head `head` that this snapshot's holder
    /// stores, a landing or a view op (for example the head a hold kept under `held/`). A move
    /// of it runs every check a pushed chain gets, the chain rules of
    /// [`Snapshot::check_quarantine`] too. A head the holder lacks is `E_BAD_INPUT`.
    pub fn check_stored_head(&self, head: Hash) -> Result<CheckedQuarantine, RdyError> {
        let read = self.read_state();
        read.ensure_current_epoch()?;
        let batch = read.reader().check_move_batch(Vec::new(), head)?;
        let purpose = if batch.head_kind() == kinds::VIEW_OP {
            StreamPurpose::ViewHistory
        } else {
            StreamPurpose::CanonHistory
        };
        self.checked(
            batch,
            purpose,
            BTreeMap::new(),
            &BTreeMap::new(),
            Vec::new(),
            Vec::new(),
        )
    }

    /// The checked quarantine of `batch` on this snapshot, with its facts.
    fn checked(
        &self,
        batch: MoveBatch,
        purpose: StreamPurpose,
        landings: BTreeMap<Hash, Option<Hash>>,
        ops: &BTreeMap<Hash, ViewOp>,
        objects: Vec<ObjectKey>,
        mut need: Vec<rdy_store::format::StoreFeature>,
    ) -> Result<CheckedQuarantine, RdyError> {
        let read = self.read_state();
        let head = batch.head();
        let head_purpose = if batch.head_kind() == kinds::VIEW_OP {
            StreamPurpose::ViewHistory
        } else {
            StreamPurpose::CanonHistory
        };
        if head_purpose != purpose {
            return Err(to_rdy(StreamError::purpose_for(
                None,
                0,
                purpose.byte(),
                head_purpose.name(),
            )));
        }
        let view = if purpose == StreamPurpose::ViewHistory {
            Some(pushed_view(read, ops, head)?)
        } else {
            None
        };
        // every move writes a hub ref, so it lists `hub_canon` (`Store::first_use`)
        need.extend(
            registered_features()
                .into_iter()
                .filter(|f| f.name == FEATURE_HUB_CANON),
        );
        let after = self
            .captured_features()
            .merged_min_rdy(&StoreFeatures::of(dedup(need)));
        let facts = QuarantineFacts {
            repo_id: self.identity().repo_id,
            purpose,
            head,
            view,
            objects,
            min_rdy_before: self.min_rdy(),
            min_rdy_after: after,
        };
        read.ensure_current_epoch()?;
        Ok(CheckedQuarantine {
            state: Arc::clone(self.shared_state()),
            batch: Arc::new(batch),
            landings,
            facts,
            overlay: Mutex::new(None),
            overlaid: Mutex::new(None),
            scratch: Mutex::new(None),
            oracle: AtomicUsize::new(0),
        })
    }

    /// The tags the push `checked` carries, before the hub's move: each version the move of the
    /// pushed chain to canon would name that this snapshot's holder does not name yet, as
    /// (tag hash, tag), with the landing the tag names in the pushed history. They are read in
    /// the holder as the push leaves it (see the module docs), as
    /// [`Snapshot::check_pushed_landing`] reads a pushed landing, where the push moves in as a
    /// seed, an extend or a force (never a hold), so a held chain's
    /// tags are carried by the push that names its head. A version the holder already names at
    /// the same landing is not carried; one it names at another landing is never moved, and the
    /// read refuses that push with the move's own `E_TAG_EXISTS`. Oldest version first, as
    /// [`Snapshot::tags`] orders them; once the push has moved in as a seed, an extend or a
    /// force, [`Snapshot::tags`] gives each row unchanged. A view push carries none. `checked`
    /// must have been checked on this snapshot (`E_BAD_INPUT` otherwise). A removal since the
    /// snapshot is `E_REDACTED_STATE`.
    pub fn pushed_tags(&self, checked: &CheckedQuarantine) -> Result<Vec<(Hash, Tag)>, RdyError> {
        checked.ensure_bound(self)?;
        let read = self.read_state();
        read.ensure_current_epoch()?;
        if checked.facts.purpose != StreamPurpose::CanonHistory {
            return Ok(vec![]);
        }
        let named = self.captured_tags();
        let out = checked
            .read_pushed(self, Snapshot::tags)?
            .into_iter()
            .filter(|(_, t)| !named.contains_key(&t.name))
            .collect();
        read.ensure_current_epoch()?;
        Ok(out)
    }

    /// The chain facts of `checked`, a landing push checked on this snapshot (ruling
    /// 2026-11-15): the snapshot's canon tip, the landings the pushed chain would add to canon's
    /// chain, whether it holds the tip, and the landings a force would take off it. A read only:
    /// [`StoreHandle::move_canon`] checks the move again under the writer. A quarantine checked
    /// on another snapshot, or a view push, is `E_BAD_INPUT`.
    pub fn canon_chain(&self, checked: &CheckedQuarantine) -> Result<ChainFacts, RdyError> {
        if !Arc::ptr_eq(&checked.state, self.shared_state()) {
            return Err(other_snapshot());
        }
        let read = self.read_state();
        read.ensure_current_epoch()?;
        if checked.facts.purpose != StreamPurpose::CanonHistory {
            return Err(RdyError::new(
                E_BAD_INPUT,
                format!("the pushed head {} is not a landing", checked.facts.head),
                "read the chain facts of a canon push",
            ));
        }
        let reader = read.reader();
        let prev_of = |h: &Hash| -> Result<Option<Option<Hash>>, RdyError> {
            if let Some(p) = checked.landings.get(h) {
                return Ok(Some(*p));
            }
            match reader.landing(h) {
                Ok(l) => Ok(Some(l.prev)),
                Err(rdy_store::StoreError::NotFound(x)) if x == *h => Ok(None),
                Err(e) => Err(e.into()),
            }
        };
        let pushed = chain(Some(checked.facts.head), &prev_of)?;
        let head = self.canon();
        let canon = chain(head, &prev_of)?;
        let in_pushed: HashSet<Hash> = pushed.iter().copied().collect();
        let in_canon: HashSet<Hash> = canon.iter().copied().collect();
        let entered = pushed
            .iter()
            .rev()
            .filter(|l| !in_canon.contains(l))
            .copied()
            .collect();
        let replaced = canon
            .iter()
            .rev()
            .filter(|l| !in_pushed.contains(l))
            .copied()
            .collect();
        let holds_expected = head.is_some_and(|t| in_pushed.contains(&t));
        read.ensure_current_epoch()?;
        Ok(ChainFacts {
            head,
            entered,
            holds_expected,
            replaced,
        })
    }

    /// The view heads the snapshot captured, in name order (see [`ViewRead`]). A later write
    /// never changes them. A removal since the snapshot is `E_REDACTED_STATE`.
    pub fn view_heads(&self) -> Result<Vec<ViewRead>, RdyError> {
        let read = self.read_state();
        read.ensure_current_epoch()?;
        let mut out = Vec::with_capacity(self.captured_views().len());
        for (name, head) in self.captured_views() {
            out.push(view_read(read, name, head)?);
        }
        read.ensure_current_epoch()?;
        Ok(out)
    }

    /// The captured head of view `name`; None when the snapshot has no such view.
    pub fn view_head(&self, name: &str) -> Result<Option<ViewRead>, RdyError> {
        let read = self.read_state();
        read.ensure_current_epoch()?;
        let out = match self.captured_views().get(name) {
            Some(head) => Some(view_read(read, name, head)?),
            None => None,
        };
        read.ensure_current_epoch()?;
        Ok(out)
    }
}

impl StoreHandle {
    /// Move `mv` of `checked`, expecting the tip or head `expected` (see the module docs), under
    /// the store's one writer: the store must be the one `checked` was made on, with no removal
    /// since its snapshot (`E_REDACTED_STATE`); then core's compare, chain rule and one batch.
    /// Returns [`Moved::Moved`] with the ref value written, or [`Moved::Behind`] with the tip or
    /// head found when the compare failed and nothing was written. A force's `replaced/` mark
    /// takes the time of the calling thread's clock.
    pub fn move_canon(
        &self,
        checked: &CheckedQuarantine,
        mv: CanonMove,
        expected: Option<Hash>,
    ) -> Result<Moved, RdyError> {
        self.move_batch(
            Some(Arc::clone(&checked.state)),
            Arc::clone(&checked.batch),
            mv,
            expected,
        )
    }

    /// Move `mv` of `batch`, expecting `expected`, under the store's one writer. With `bound`,
    /// the state the batch was checked on, the store must be that state's, with no removal since
    /// it. A scratch holder passes none: its store is a load of that state.
    fn move_batch(
        &self,
        bound: Option<Arc<ReadState>>,
        batch: Arc<MoveBatch>,
        mv: CanonMove,
        expected: Option<Hash>,
    ) -> Result<Moved, RdyError> {
        let at_ms = rdy_engine::now_ms();
        with_writer_result(self.local(), move |rdy| {
            if let Some(state) = &bound {
                if state.root() != rdy.root() {
                    return Err(other_store());
                }
                state.ensure_current_epoch()?;
            }
            // core seals an open batch, moves, and publishes again; a move that carried a
            // removal starts the read caches over, so this handle reuses no older read
            rdy_engine::stream_take::move_canon(rdy, &batch, &mv, expected, at_ms)
        })
    }
}

/// A landing's `prev` (outer none: the landing is not found).
type PrevOf<'a> = &'a dyn Fn(&Hash) -> Result<Option<Option<Hash>>, RdyError>;

/// The landings of the chain from `tip` back by `prev`, newest first, as far as `prev_of` finds
/// them, and at most [`MAX_HISTORY_DEPTH`].
fn chain(tip: Option<Hash>, prev_of: PrevOf<'_>) -> Result<Vec<Hash>, RdyError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut at = tip;
    while let Some(h) = at {
        if out.len() as u64 >= MAX_HISTORY_DEPTH || !seen.insert(h) {
            break;
        }
        let Some(prev) = prev_of(&h)? else {
            break;
        };
        out.push(h);
        at = prev;
    }
    Ok(out)
}

/// The view and root of a pushed view op `head`, through the pushed ops `ops` and the store.
fn pushed_view(
    read: &ReadState,
    ops: &BTreeMap<Hash, ViewOp>,
    head: Hash,
) -> Result<PushedView, RdyError> {
    let op_of = |h: &Hash| -> Result<ViewOp, RdyError> {
        match ops.get(h) {
            Some(op) => Ok(op.clone()),
            None => Ok(read.reader().view_op(h)?),
        }
    };
    let name = op_of(&head)?.view;
    let mut root = head;
    let mut n = 0u64;
    while let Some(prev) = op_of(&root)?.prev {
        n += 1;
        if n >= MAX_HISTORY_DEPTH {
            return Err(to_rdy(StreamError::limit(
                None,
                0,
                rdy_store::stream_error::LIMIT_HISTORY_DEPTH,
            )));
        }
        root = prev;
    }
    Ok(PushedView { name, root })
}

/// The read of view `name`'s captured `head`, with its chain's root.
fn view_read(
    read: &ReadState,
    name: &str,
    head: &rdy_store::view::ViewHead,
) -> Result<ViewRead, RdyError> {
    let root = read.reader().view_chain_root(name, &head.head)?;
    Ok(ViewRead {
        name: name.to_string(),
        root,
        head: head.head,
        base: head.base,
        len: head.len,
        owner: head.owner.clone(),
        pinned: head.pinned,
        closed: head.closed,
        last_write_ms: head.last_write_ms,
    })
}

/// `features` with one entry per name, the first kept.
fn dedup(features: Vec<rdy_store::format::StoreFeature>) -> Vec<rdy_store::format::StoreFeature> {
    let mut seen = HashSet::new();
    features
        .into_iter()
        .filter(|f| seen.insert(f.name.clone()))
        .collect()
}

#[cfg(test)]
mod scratch_tests {
    use super::*;

    /// A scratch directory under the system's temporary directory, the default check directory.
    fn private_scratch_dir(
        harden: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> Result<tempfile::TempDir, RdyError> {
        super::private_scratch_dir(&std::env::temp_dir(), harden)
    }

    /// A holder in a fresh directory, with its snapshot.
    fn source() -> (tempfile::TempDir, StoreHandle) {
        let dir = tempfile::tempdir().unwrap();
        let h = StoreHandle::create_holder(&dir.path().join("src"), RepoId::new()).unwrap();
        (dir, h)
    }

    #[test]
    fn r62013_scratch_is_private_before_dump() {
        let mut seen = Vec::new();
        let a = private_scratch_dir(|p| {
            // the pre-dump seam: the directory exists and is empty
            assert_eq!(std::fs::read_dir(p).unwrap().count(), 0);
            harden(p)
        })
        .unwrap();
        let b = private_scratch_dir(harden).unwrap();
        seen.push(a.path().to_path_buf());
        seen.push(b.path().to_path_buf());
        assert_ne!(seen[0], seen[1]);
        for d in &seen {
            let open = rdy_store::pio::open_dir(d).unwrap();
            let p = rdy_store::pio::privacy(&open).unwrap();
            assert!(p.mine && p.private);
        }
        // a failed hardening refuses and removes the empty directory
        let mut path = None;
        let e = private_scratch_dir(|p| {
            path = Some(p.to_path_buf());
            Err(std::io::Error::other("no"))
        })
        .unwrap_err();
        assert_eq!(e.code, E_IO);
        assert_eq!(
            e.message,
            "the landing-check scratch directory is not private"
        );
        assert!(!path.unwrap().exists());
    }

    #[test]
    fn r62013_scratch_closes_holder_before_cleanup() {
        let dir = private_scratch_dir(harden).unwrap();
        let path = dir.path().to_path_buf();
        let root = path.join("holder");
        let mut s = Scratch::empty(dir);
        s.handle = Some(StoreHandle::create_holder(&root, RepoId::new()).unwrap());
        s.snap = Some(s.handle.as_ref().unwrap().snapshot().unwrap());
        assert!(root.exists());
        drop(s);
        // the holder was closed first, so its lock no longer blocks removal and the tree is gone
        assert!(!path.exists());
    }

    #[test]
    fn r62013_failed_scratch_leaves_no_dump() {
        let (_keep, src) = source();
        let snap = src.snapshot().unwrap();
        let dir = private_scratch_dir(harden).unwrap();
        let path = dir.path().to_path_buf();
        let mut s = Scratch::empty(dir);
        // the dump exists at the start of copy_of; a failed load leaves nothing behind
        std::fs::write(path.join("holder"), b"in the way").unwrap();
        let r = s.copy_of(&snap);
        assert!(r.is_err());
        drop(s);
        assert!(!path.exists());
        assert!(!path.join("holder.rdydump").exists());
    }

    #[test]
    fn r62013_scratch_never_changes_the_source_holder() {
        let (_keep, src) = source();
        let snap = src.snapshot().unwrap();
        let canon = snap.canon();
        let d0 = tempfile::tempdir().unwrap();
        let before = src.dump(&d0.path().join("a.rdydump")).unwrap();
        let mut s = Scratch::empty(private_scratch_dir(harden).unwrap());
        s.copy_of(&snap).unwrap();
        drop(s);
        let after = src.dump(&d0.path().join("b.rdydump")).unwrap();
        assert_eq!(snap.canon(), canon);
        assert_eq!(src.snapshot().unwrap().canon(), canon);
        assert_eq!(before.chain_end(), after.chain_end());
    }
}
