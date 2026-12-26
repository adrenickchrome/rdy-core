//! scc1 (D-DZDB7, D-R80JP, D-47HVF): a holder's canon. The feature `hub_canon` opens `canon`,
//! `view/`, `held/` and `replaced/` in a holder; five checked moves write them; a failed
//! compare writes nothing; each ref family is closed on write, replay, ingest and fsck.
//!
//! The pushed objects are built in a scratch holder (`Src`) by hand, as the holder check's own
//! tests build them, and copied frame by frame into a move batch.
use rdy_model::*;
use rdy_store::dump::DumpBatch;
use rdy_store::fileid::FileId;
use rdy_store::hub_canon::{
    self, CANON_REF, CanonMove, HOLD_REASON, MoveBatch, Moved, PreparedMove, Replaced,
    ReplacedKind, SEED_REASON, held_ref, replaced_ref,
};
use rdy_store::ingest::Ingest;
use rdy_store::overlay_reader::MoveOverlay;
use rdy_store::segment::Location;
use rdy_store::sync_stream::StreamPurpose;
use rdy_store::view::{Owner, ViewHead, ViewOp, ViewOpKind};
use rdy_store::{Store, StoreError, codec, kinds};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const ORIGIN: Location = Location {
    segment: 0,
    offset: 0,
};

/// The writer's clock of every move here (injected).
const AT: i64 = 1_700_000_000_123;

fn prov(at: i64) -> Provenance {
    Provenance {
        actor: "human:a".into(),
        run: None,
        role: Role::Approver,
        at_ms: at,
    }
}

fn block(id: &str, body: &str) -> Block {
    Block {
        id: BlockId::parse(id).unwrap(),
        block_type: "claim".into(),
        parent: None,
        order: "a".into(),
        fields: BTreeMap::new(),
        body: body.into(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

fn change(ops: Vec<Op>, deps: Vec<Hash>, message: &str) -> Change {
    Change {
        view: "work".into(),
        ops,
        deps,
        provenance: prov(1),
        justification: None,
        message: message.into(),
        links: ChangeLinks::default(),
        read_identity: None,
    }
}

fn landing_record(
    proposal: Hash,
    prev: Option<Hash>,
    state: Hash,
    changes: &[Hash],
) -> LandingRecord {
    LandingRecord {
        proposal,
        prev,
        state,
        approved_by: prov(3),
        changes: changes.to_vec(),
        chosen: None,
        checks: vec![],
        assurance: Assurance::Local,
        relayed_by: None,
        relay_evidence: None,
        approved_version: None,
        rebased_from: vec![],
        evidence: None,
        assessment: None,
        policy: None,
        read_identity: None,
    }
}

fn holder(dir: &Path, name: &str) -> Store {
    Store::create_holder(&dir.join(name), RepoId([7; 16])).unwrap()
}

/// A scratch holder whose writes are pushed: each step's new frames are one move batch.
struct Src {
    s: Store,
    /// The blocks of each landing's state.
    states: BTreeMap<Hash, Vec<Block>>,
}

type Records = Vec<(u8, Vec<u8>)>;

impl Src {
    fn new(dir: &Path, name: &str) -> Src {
        Src {
            s: holder(dir, name),
            states: BTreeMap::new(),
        }
    }

    /// The sync frames `f` writes, in log order.
    fn capture(&mut self, f: impl FnOnce(&mut Src)) -> Records {
        let from = self.s.log_end();
        f(self);
        let mut out = vec![];
        self.s
            .reader()
            .for_each_frame_from(from, self.s.log_end(), |_, raw, _, payload, _| {
                if rdy_store::sync_stream::is_sync_kind(codec::logical_kind(raw)) {
                    out.push((raw, payload.to_vec()));
                }
                Ok(())
            })
            .unwrap();
        out
    }

    /// Lands one change that creates block `id` with `body` on `prev`: the block, the change,
    /// the snapshot, the proposal, the landing and its delta. Returns the landing and the
    /// frames.
    fn land(&mut self, prev: Option<Hash>, id: &str, body: &str) -> (Hash, Records) {
        self.land_with(prev, id, body, &[], &[])
    }

    /// [`Src::land`] whose change depends on `deps` too, and whose landing lists the changes
    /// `again` after its own.
    fn land_with(
        &mut self,
        prev: Option<Hash>,
        id: &str,
        body: &str,
        deps: &[Hash],
        again: &[Hash],
    ) -> (Hash, Records) {
        let mut landing = Hash([0; 32]);
        let recs = self.capture(|src| {
            let b = block(id, body);
            let s = &mut src.s;
            s.put(kinds::BLOCK, &b).unwrap();
            let mut on = prev
                .map(|p| s.reader().landing(&p).unwrap().changes)
                .unwrap_or_default();
            on.extend_from_slice(deps);
            let c = s
                .put(
                    kinds::CHANGE,
                    &change(vec![Op::Create { block: b.clone() }], on, body),
                )
                .unwrap();
            let mut blocks = prev.map(|p| src.states[&p].clone()).unwrap_or_default();
            blocks.push(b);
            let state = StateSnapshot {
                blocks: blocks
                    .iter()
                    .map(|b| (b.id.clone(), b.version_hash()))
                    .collect(),
            };
            let state = src.s.put(kinds::SNAPSHOT, &state).unwrap();
            let changes: Vec<Hash> = [c].iter().chain(again).copied().collect();
            let proposal = Proposal {
                stable: None,
                prev: None,
                title: body.into(),
                view: "work".into(),
                changes: changes.clone(),
                alternative: None,
                provenance: prov(2),
                canon_at: prev,
                summary: None,
            };
            let proposal = src.s.put(kinds::PROPOSAL, &proposal).unwrap();
            let rec = landing_record(proposal, prev, state, &changes);
            landing = src.s.put_landing_for_tests(&rec).unwrap();
            src.states.insert(landing, blocks);
        });
        (landing, recs)
    }

    /// Writes view op `op` of view `view` after `prev`; returns its id and frames.
    fn op(
        &mut self,
        view: &str,
        prev: Option<Hash>,
        op: ViewOpKind,
        actor: &str,
    ) -> (Hash, Records) {
        let mut id = Hash([0; 32]);
        let recs = self.capture(|src| {
            let o = ViewOp {
                view: view.into(),
                prev,
                op,
                actor: actor.into(),
                run: None,
                at_ms: 40,
            };
            id = src.s.put(kinds::VIEW_OP, &o).unwrap();
        });
        (id, recs)
    }
}

fn cat(parts: &[&Records]) -> Records {
    parts.iter().flat_map(|r| r.iter().cloned()).collect()
}

/// Checks `records` with `head` against `s` and moves.
fn mv(
    s: &mut Store,
    records: Records,
    head: Hash,
    m: CanonMove,
    expected: Option<Hash>,
) -> Result<Moved, StoreError> {
    let batch = s.reader().check_move_batch(records, head)?;
    s.move_canon(&batch, &m, expected, AT)
}

fn refused(r: Result<Moved, StoreError>) -> String {
    match r {
        Err(StoreError::Refused(m)) => m,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Every ref of `s` and its log end: what a move that writes nothing leaves.
/// A store's log end, refs and feature names.
type State = (Location, Vec<(String, Vec<u8>)>, Vec<String>);

fn state(s: &Store) -> State {
    let features = s
        .features()
        .features
        .iter()
        .map(|f| f.name.clone())
        .collect();
    (
        s.log_end(),
        s.reader().refs_with_prefix("").unwrap(),
        features,
    )
}

fn has_hub(s: &Store) -> bool {
    s.features().has(rdy_store::format::FEATURE_HUB_CANON)
}

fn format_has_hub(dir: &Path) -> bool {
    rdy_store::format::read_format_file(dir)
        .unwrap()
        .unwrap()
        .has(rdy_store::format::FEATURE_HUB_CANON)
}

/// Every byte of a holder's directory but its derived index file, by relative path: a refused
/// move leaves them as they were. The store's `lock` file, which a live holder locks over its
/// whole range and never writes, counts by its length: on Windows a read of a locked range fails
/// (os error 33), and its metadata is readable while it is locked.
fn bytes_of(dir: &Path) -> BTreeMap<String, Hash> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeMap<String, Hash>) {
        for entry in std::fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().display().to_string();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.parent() == Some(root) && path.file_name().is_some_and(|n| n == "lock") {
                let len = std::fs::metadata(&path).unwrap().len();
                out.insert(name, Hash::of(&len.to_le_bytes()));
            } else if path.file_name().is_some_and(|n| n != "index.redb") {
                out.insert(name, Hash::of(&std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// The plans a holder checked and prepared of one head it holds: a plain batch and a pushed
/// history that carries a removal, each as a batch and as a prepared move.
struct Plans {
    batch: MoveBatch,
    prepared: PreparedMove,
    history: MoveBatch,
    history_prepared: PreparedMove,
}

/// `records` of a landing's push, less its block: what a push leaves out of what its holder
/// already has. The holder it was checked on resolves the block; another that lacks it cannot.
fn without_blocks(records: &Records) -> Records {
    records
        .iter()
        .filter(|(raw, _)| codec::logical_kind(*raw) != kinds::BLOCK)
        .cloned()
        .collect()
}

fn plans_of(holder: &Store, head: Hash, records: Records) -> Plans {
    assert!(!records.is_empty());
    let batch = holder.reader().check_move_batch(records, head).unwrap();
    let prepared = holder
        .prepare_move(&batch, &CanonMove::Seed, None, AT)
        .unwrap();
    let history = holder
        .reader()
        .check_history_move_batch(vec![], head, vec![], StreamPurpose::CanonHistory)
        .unwrap();
    let history_prepared = holder
        .prepare_move(&history, &CanonMove::Seed, None, AT)
        .unwrap();
    assert!(history_prepared.removes());
    Plans {
        batch,
        prepared,
        history,
        history_prepared,
    }
}

/// Offers each of `plans` to `other`, a holder at the log position the plans were checked at that
/// lacks what they rely on (the plain ones a block they leave out, the pushed histories their
/// head): each must be refused, with its refs, bytes, index and integrity as they were.
fn assert_refused_and_unchanged(other: &mut Store, plans: Plans) {
    let dir = other.dir().to_path_buf();
    let before = state(other);
    let bytes = bytes_of(&dir);
    let index = other.index_dump_for_tests().unwrap();
    let check = |other: &Store, what: &str| {
        assert_eq!(state(other), before, "{what}");
        assert_eq!(bytes_of(&dir), bytes, "{what}");
        assert_eq!(other.index_dump_for_tests().unwrap(), index, "{what}");
        assert_eq!(other.canon_head().unwrap(), None, "{what}");
        other.check_holder().expect(what);
    };
    let Plans {
        batch,
        prepared,
        history,
        history_prepared,
    } = plans;
    for (what, batch, says) in [
        ("batch", &batch, "which is not stored"),
        ("history batch", &history, "pushed head"),
    ] {
        let message = refused(other.move_canon(batch, &CanonMove::Seed, None, AT));
        assert!(message.contains(says), "{what}: {message}");
        check(other, what);
    }
    for (what, prepared, says) in [
        ("prepared", prepared, "which is not stored"),
        ("history prepared", history_prepared, "pushed head"),
    ] {
        let message = refused(other.apply_move(prepared));
        assert!(message.contains(says), "{what}: {message}");
        check(other, what);
    }
}

#[test]
fn scc1_checked_move_is_bound_to_its_holder_even_at_equal_log_location() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (a_head, a_records) = src.land(None, "b-00001", "one");
    let (_, b_records) = src.land(None, "b-00002", "two");
    let mut a = holder(dir.path(), "a");
    let mut b = holder(dir.path(), "b");
    a.write(a_records.clone()).unwrap();
    b.write(b_records).unwrap();
    let plans = plans_of(&a, a_head, without_blocks(&a_records));
    assert_eq!(plans.batch.checked_at(), b.log_end());
    assert_eq!(plans.prepared.checked_at(), b.log_end());
    assert!(!b.reader().has_kind(kinds::LANDING, &a_head).unwrap());
    let batch = plans.batch.clone();
    assert_refused_and_unchanged(&mut b, plans);

    // The same checked plan remains valid on its originating holder at that location.
    assert_eq!(a.log_end(), batch.checked_at());
    assert_eq!(
        a.move_canon(&batch, &CanonMove::Seed, None, AT).unwrap(),
        Moved::Moved { tip: a_head }
    );
    a.check_holder().unwrap();
}

#[test]
fn scc1_prepared_move_commits_on_its_own_holder_and_not_on_another_at_equal_location() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (a_head, a_records) = src.land(None, "b-00001", "one");
    let (_, b_records) = src.land(None, "b-00002", "two");
    let mut a = holder(dir.path(), "a");
    let mut b = holder(dir.path(), "b");
    a.write(a_records.clone()).unwrap();
    b.write(b_records).unwrap();
    let batch = a
        .reader()
        .check_move_batch(without_blocks(&a_records), a_head)
        .unwrap();
    // prepared on A (through its reader, as a read-only caller does), applied on B
    let prepared = a
        .reader()
        .prepare_move(&batch, &CanonMove::Seed, None, AT)
        .unwrap();
    let before = state(&b);
    let message = refused(b.apply_move(prepared));
    assert!(message.contains("which is not stored"), "{message}");
    assert_eq!(state(&b), before);
    b.check_holder().unwrap();
    // prepared and applied on A, as the same holder: written exactly as prepared
    let prepared = a
        .reader()
        .prepare_move(&batch, &CanonMove::Seed, None, AT)
        .unwrap();
    let frames = prepared.frames().len();
    assert!(frames > 0);
    let end = a.log_end();
    assert_eq!(
        a.apply_move(prepared).unwrap(),
        Moved::Moved { tip: a_head }
    );
    assert_ne!(a.log_end(), end);
    a.check_holder().unwrap();
}

/// Two sibling landings X and X2 of equal frame lengths, a holder A that prepared a seed of X
/// and an overlay built from it, and a reader of A under that overlay (it stands at the
/// overlay's end).
struct Overlaid {
    a: Store,
    x: Hash,
    x_records: Records,
    x2: Hash,
    x2_records: Records,
    reader: rdy_store::StoreReader,
    src: Src,
}

fn overlaid(dir: &Path) -> Overlaid {
    let mut src = Src::new(dir, "src");
    let (x, x_records) = src.land(None, "b-00001", "one");
    let (x2, x2_records) = src.land(None, "b-00002", "two");
    let a = holder(dir, "a");
    let batch = a.reader().check_move_batch(x_records.clone(), x).unwrap();
    let prepared = a
        .reader()
        .prepare_move(&batch, &CanonMove::Seed, None, AT)
        .unwrap();
    let overlay = Arc::new(MoveOverlay::of(&prepared).unwrap());
    let reader = a.reader().with_overlay(overlay).unwrap();
    Overlaid {
        a,
        x,
        x_records,
        x2,
        x2_records,
        reader,
        src,
    }
}

/// A takes the write of X2, a different one of the same length as the overlay's: it stands at
/// the position the overlay ends at.
fn take_x2(a: &mut Store, x2: Hash, x2_records: Records, overlay_end: Location) {
    assert_eq!(
        mv(a, x2_records, x2, CanonMove::Seed, None).unwrap(),
        Moved::Moved { tip: x2 }
    );
    assert_eq!(a.log_end(), overlay_end);
}

/// What a refused move leaves: refs, bytes and integrity of `a` as `before` and `bytes` say.
fn assert_unchanged(a: &Store, before: &State, bytes: &BTreeMap<String, Hash>, canon: Hash) {
    assert_eq!(&state(a), before);
    assert_eq!(&bytes_of(a.dir()), bytes);
    assert_eq!(a.canon_head().unwrap(), Some(canon));
    a.check_holder().unwrap();
}

#[test]
fn scc1_checked_move_on_an_overlaid_reader_is_not_trusted_by_its_live_holder() {
    let dir = tempfile::tempdir().unwrap();
    let Overlaid {
        mut a,
        x,
        x_records,
        x2,
        x2_records,
        reader,
        ..
    } = overlaid(dir.path());
    // checked under the overlay, which holds X's block the push leaves out
    let plan = reader
        .check_move_batch(without_blocks(&x_records), x)
        .unwrap();
    let prepared_end = plan.checked_at();
    take_x2(&mut a, x2, x2_records, prepared_end);
    assert!(!a.reader().has_kind(kinds::LANDING, &x).unwrap());
    let (before, bytes) = (state(&a), bytes_of(a.dir()));
    let message = refused(a.move_canon(&plan, &CanonMove::Force, Some(x2), AT));
    assert!(message.contains("which is not stored"), "{message}");
    assert_unchanged(&a, &before, &bytes, x2);
}

#[test]
fn scc1_prepared_move_on_an_overlaid_reader_is_not_applied_by_its_live_holder() {
    let dir = tempfile::tempdir().unwrap();
    let Overlaid {
        mut a,
        x,
        x2,
        x2_records,
        reader,
        mut src,
        ..
    } = overlaid(dir.path());
    let (y, y_records) = src.land(Some(x), "b-00003", "three");
    let plan = reader.check_move_batch(y_records, y).unwrap();
    let prepared = reader
        .prepare_move(&plan, &CanonMove::Extend, Some(x), AT)
        .unwrap();
    take_x2(&mut a, x2, x2_records, prepared.checked_at());
    let (before, bytes) = (state(&a), bytes_of(a.dir()));
    let index = a.index_dump_for_tests().unwrap();
    // canon is X2 and X was never stored here: the move is not applied, whichever check says so
    match a.apply_move(prepared) {
        Ok(Moved::Behind { tip }) => assert_eq!(tip, Some(x2)),
        Err(StoreError::Refused(m)) => assert!(m.contains("not stored"), "{m}"),
        other => panic!("expected the move to be refused or behind, got {other:?}"),
    }
    assert_unchanged(&a, &before, &bytes, x2);
    assert_eq!(a.index_dump_for_tests().unwrap(), index);
}

/// How the holder that took a plan's place came to stand at its path.
#[derive(Clone, Copy, Debug)]
enum Replacement {
    /// The old holder's directory was renamed away and a new holder created at the path.
    Renamed,
    /// The old holder's directory was deleted and a new holder created at the path, whose
    /// directory has the very file identity the old one had (a filesystem recycles it).
    Recreated,
}

/// A plan checked and prepared on a holder, then the holder replaced at the same path and log
/// position by another that lacks the plan's head: the replacement refuses every plan.
fn replaced_holder_refuses(how: Replacement) {
    // the build's own scratch directory: a filesystem that recycles identities, where the
    // system's may not (a memory filesystem numbers each directory anew)
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR"));
    std::fs::create_dir_all(scratch).unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (a_head, a_records) = src.land(None, "b-00001", "one");
    let (_, b_records) = src.land(None, "b-00002", "two");
    let path = dir.path().join("holder");
    let mut a = holder(dir.path(), "holder");
    a.write(a_records.clone()).unwrap();
    let identity = FileId::lstat(&path).unwrap();
    let plans = plans_of(&a, a_head, without_blocks(&a_records));
    let checked_at = plans.batch.checked_at();
    drop(a);
    match how {
        Replacement::Renamed => std::fs::rename(&path, dir.path().join("old-holder")).unwrap(),
        Replacement::Recreated => {
            std::fs::remove_dir_all(&path).unwrap();
            // take directories until one is given the old identity (the others stay, so each
            // is a new one), then keep that one for the new holder
            let mut taken = 0;
            loop {
                std::fs::create_dir(&path).unwrap();
                if FileId::lstat(&path).unwrap() == identity || taken == 256 {
                    break;
                }
                std::fs::rename(&path, dir.path().join(format!("taken-{taken}"))).unwrap();
                taken += 1;
            }
            let collided = FileId::lstat(&path).unwrap() == identity;
            assert!(
                collided || !recycles_identities(dir.path()),
                "a filesystem that recycles identities gave the new directory another"
            );
            eprintln!("the new holder's directory has the old one's identity: {collided}");
        }
    }
    let mut b = holder(dir.path(), "holder");
    b.write(b_records).unwrap();
    assert_eq!(checked_at, b.log_end());
    assert!(!b.reader().has_kind(kinds::LANDING, &a_head).unwrap());
    assert_refused_and_unchanged(&mut b, plans);
}

/// Whether a directory made where another was just removed has that one's identity here.
fn recycles_identities(dir: &Path) -> bool {
    let probe = dir.join("probe");
    std::fs::create_dir(&probe).unwrap();
    let first = FileId::lstat(&probe).unwrap();
    std::fs::remove_dir(&probe).unwrap();
    std::fs::create_dir(&probe).unwrap();
    let again = FileId::lstat(&probe).unwrap();
    std::fs::remove_dir(&probe).unwrap();
    first == again
}

#[test]
fn scc1_checked_move_rechecks_replaced_holder_at_same_path_and_location() {
    replaced_holder_refuses(Replacement::Renamed);
}

#[test]
fn scc1_checked_move_rechecks_recreated_holder_with_the_same_file_identity() {
    replaced_holder_refuses(Replacement::Recreated);
}

#[test]
fn scc1_feature_first_ref_and_rollback_are_one_batch() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let mut h = holder(dir.path(), "h");
    let hdir = dir.path().join("h");
    // an upload alone never lists the feature
    h.write(r1.clone()).unwrap();
    assert!(!has_hub(&h));
    assert!(!format_has_hub(&hdir));
    // a move whose sync fails leaves objects, refs, features, FORMAT and the index as they were
    let before = state(&h);
    let index = h.index_dump_for_tests().unwrap();
    let batch = h.reader().check_move_batch(vec![], l1).unwrap();
    h.fail_next_sync();
    assert!(h.move_canon(&batch, &CanonMove::Seed, None, AT).is_err());
    assert_eq!(state(&h), before);
    assert_eq!(h.index_dump_for_tests().unwrap(), index);
    assert!(!has_hub(&h));
    assert!(!format_has_hub(&hdir));
    assert_eq!(h.canon_head().unwrap(), None);
    // the move that lands: the feature ref and canon in the one batch it writes
    let from = h.log_end();
    let moved = h.move_canon(&batch, &CanonMove::Seed, None, AT).unwrap();
    assert_eq!(moved, Moved::Moved { tip: l1 });
    assert_eq!(h.canon_head().unwrap(), Some(l1));
    assert!(has_hub(&h));
    assert!(format_has_hub(&hdir));
    let mut frames = vec![];
    h.reader()
        .for_each_frame_from(from, h.log_end(), |_, raw, _, payload, _| {
            frames.push((codec::logical_kind(raw), payload.to_vec()));
            Ok(())
        })
        .unwrap();
    let names: Vec<String> = frames
        .iter()
        .filter(|(k, _)| *k == kinds::REF_UPDATE)
        .map(|(_, p)| postcard::from_bytes::<kinds::RefUpdate>(p).unwrap().name)
        .collect();
    assert_eq!(names, [CANON_REF, rdy_store::format::REF_STORE_FEATURES]);
    let markers = frames
        .iter()
        .filter(|(k, _)| *k == kinds::BATCH_COMMIT)
        .count();
    assert_eq!(markers, 1, "one batch");
    // a public write of a hub ref is refused in a holder
    let w = h.set_refs(vec![(CANON_REF.into(), l1.0.to_vec())]);
    assert!(
        matches!(&w, Err(StoreError::Refused(m)) if m == "a holder store cannot write ref canon"),
        "{w:?}"
    );
    // fsck and a reindex agree
    h.check_holder().unwrap();
    h.reindex().unwrap();
    assert_eq!(h.canon_head().unwrap(), Some(l1));
    // a later move lists nothing new
    let (l2, r2) = src.land(Some(l1), "b-00002", "two");
    let from = h.log_end();
    mv(&mut h, r2, l2, CanonMove::Extend, Some(l1)).unwrap();
    let mut features_refs = 0;
    h.reader()
        .for_each_frame_from(from, h.log_end(), |_, raw, _, payload, _| {
            if codec::logical_kind(raw) == kinds::REF_UPDATE
                && postcard::from_bytes::<kinds::RefUpdate>(payload)
                    .unwrap()
                    .name
                    == rdy_store::format::REF_STORE_FEATURES
            {
                features_refs += 1;
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(features_refs, 0);
}

/// Every batch of `s`'s log.
fn batches(s: &Store) -> Vec<DumpBatch> {
    let mut out = vec![];
    s.reader()
        .for_each_batch_after(ORIGIN, s.log_end(), &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
    out
}

/// The text of the first refusal an ingest of `s`'s batches meets.
fn ingest_refusal(s: &Store, to: &Path) -> String {
    let mut i = Ingest::create(to).unwrap();
    for (n, b) in batches(s).iter().enumerate() {
        if let Err(e) = i.batch(n as u64, b) {
            return e.to_string();
        }
    }
    panic!("the ingest took every batch");
}

#[test]
fn scc1_holder_ref_families_stay_closed() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let (l2, r2) = src.land(Some(l1), "b-00002", "two");
    let (create, rc) = src.op(
        "main",
        None,
        ViewOpKind::Create {
            base: None,
            owner: None,
            pinned: false,
        },
        "human:a",
    );
    // each case: a holder with canon at l1 (the feature listed), then one forged ref
    let mark = |kind: u8, by: Hash, tail: &[u8]| {
        let mut v = postcard::to_allocvec(&(kind, by, AT)).unwrap();
        v.extend_from_slice(tail);
        v
    };
    let cases: Vec<(&str, String, Vec<u8>, String)> = vec![
        (
            "a nonempty held value",
            held_ref(&l2),
            vec![1],
            "the value of a held ref is empty, not 1 bytes".into(),
        ),
        (
            "a held name that is not hex",
            format!("held/{}", "G".repeat(64)),
            vec![],
            "the name is not 64 lowercase hex digits".into(),
        ),
        (
            "a malformed mark",
            replaced_ref(&l1),
            vec![0, 1, 2],
            "not a replaced mark".into(),
        ),
        (
            "an unknown kind",
            replaced_ref(&l1),
            mark(2, l2, &[]),
            "kind 2 is not landing (0) or view op (1)".into(),
        ),
        (
            "trailing bytes",
            replaced_ref(&l1),
            mark(0, l2, &[9]),
            "1 trailing bytes after the replaced mark".into(),
        ),
        (
            "a mark whose target is of another kind",
            replaced_ref(&l1),
            mark(1, create, &[]),
            format!("it names view op {l1}, which is not stored"),
        ),
        (
            "a mark whose replacement is not stored",
            replaced_ref(&l1),
            mark(0, Hash([3; 32]), &[]),
            format!("it names landing {}, which is not stored", Hash([3; 32])),
        ),
        (
            "a canon that is no landing",
            CANON_REF.into(),
            create.0.to_vec(),
            format!("it names landing {create}, which is not stored"),
        ),
        (
            "a view head with an owner",
            "view/main".into(),
            postcard::to_allocvec(&ViewHead {
                head: create,
                base: None,
                len: 0,
                owner: Some(Owner {
                    actor: "human:a".into(),
                    run: None,
                }),
                pinned: false,
                closed: false,
                last_write_ms: 40,
            })
            .unwrap(),
            "a holder's view head has no owner and no pin".into(),
        ),
    ];
    for (i, (what, name, value, want)) in cases.into_iter().enumerate() {
        let mut h = holder(dir.path(), &format!("h{i}"));
        h.write(cat(&[&r1, &r2, &rc])).unwrap();
        mv(&mut h, vec![], l1, CanonMove::Seed, None).unwrap();
        h.set_refs_unchecked_for_tests(vec![(name.clone(), value)])
            .unwrap();
        // fsck
        let text = h.check_holder().unwrap_err().to_string();
        assert!(
            text.contains(&name) && text.contains(&want),
            "{what}: fsck: {text}"
        );
        // ingest of the same log
        let text = ingest_refusal(&h, &dir.path().join(format!("in{i}")));
        assert!(
            text.contains(&name) && text.contains(&want),
            "{what}: ingest: {text}"
        );
        // replay: a reindex
        let text = h.reindex().unwrap_err().to_string();
        assert!(
            text.contains(&name) && text.contains(&want),
            "{what}: replay: {text}"
        );
    }
    // a hub ref in a holder that never listed the feature
    let mut h = holder(dir.path(), "plain");
    h.write(r1.clone()).unwrap();
    h.set_refs_unchecked_for_tests(vec![(held_ref(&l1), vec![])])
        .unwrap();
    let want = format!("holder ref {} is not allowed", held_ref(&l1));
    let text = h.check_holder().unwrap_err().to_string();
    assert!(text.contains(&want), "fsck: {text}");
    let text = ingest_refusal(&h, &dir.path().join("in-plain"));
    assert!(text.contains(&want), "ingest: {text}");
    let text = h.reindex().unwrap_err().to_string();
    assert!(text.contains(&want), "replay: {text}");
    // a well-formed mark decodes back, and its encoding is the postcard of its three fields
    let m = Replaced {
        kind: ReplacedKind::ViewOp,
        by: create,
        at_ms: AT,
    };
    assert_eq!(m.encode(), mark(1, create, &[]));
    assert_eq!(Replaced::decode(&m.encode()).unwrap(), m);
    assert!(hub_canon::is_hub_ref("view/main") && !hub_canon::is_hub_ref("tag/v1"));
}

#[test]
fn scc1_seed_extend_force_hold_and_view_check_chains() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let (l2, r2) = src.land(Some(l1), "b-00002", "two");
    let (l2b, r2b) = src.land(Some(l1), "b-00003", "two-b");
    let (f1, rf1) = src.land(None, "b-00004", "other");
    let mut h = holder(dir.path(), "h");
    // seed: a complete chain, from an upload history the holder already holds
    h.write(r1.clone()).unwrap();
    assert_eq!(
        mv(&mut h, vec![], l1, CanonMove::Seed, None).unwrap(),
        Moved::Moved { tip: l1 }
    );
    // extend: the chain holds the tip
    assert_eq!(
        mv(&mut h, r2.clone(), l2, CanonMove::Extend, Some(l1)).unwrap(),
        Moved::Moved { tip: l2 }
    );
    assert_eq!(h.canon_head().unwrap(), Some(l2));
    // hold: a chain that holds a landing of canon; only held/<head> is written
    let before = h.canon_head().unwrap();
    assert_eq!(
        mv(&mut h, r2b.clone(), l2b, CanonMove::Hold, Some(l2)).unwrap(),
        Moved::Moved { tip: l2b }
    );
    assert_eq!(h.canon_head().unwrap(), before);
    assert_eq!(h.reader().get_ref(&held_ref(&l2b)).unwrap(), Some(vec![]));
    // force: a chain that does not hold the tip; the tip is marked replaced, at the writer's clock
    assert_eq!(
        mv(&mut h, rf1.clone(), f1, CanonMove::Force, Some(l2)).unwrap(),
        Moved::Moved { tip: f1 }
    );
    assert_eq!(h.canon_head().unwrap(), Some(f1));
    let mark = h.reader().get_ref(&replaced_ref(&l2)).unwrap().unwrap();
    assert_eq!(
        Replaced::decode(&mark).unwrap(),
        Replaced {
            kind: ReplacedKind::Landing,
            by: f1,
            at_ms: AT
        }
    );
    // a view: a new view's chain from its root, then an extension of the hub's head
    let (create, rc) = src.op(
        "main",
        None,
        ViewOpKind::Create {
            base: None,
            owner: None,
            pinned: false,
        },
        "human:a",
    );
    let (close, rclose) = src.op(
        "main",
        Some(create),
        ViewOpKind::Close {
            reason: "done".into(),
        },
        "human:a",
    );
    let set = |root| CanonMove::SetViewHead {
        name: "main".into(),
        root,
    };
    assert_eq!(
        mv(&mut h, cat(&[&rc, &rclose]), close, set(create), None).unwrap(),
        Moved::Moved { tip: close }
    );
    let head = h.view_head("main").unwrap().unwrap();
    assert_eq!(
        head,
        ViewHead {
            head: close,
            base: None,
            len: 0,
            owner: None,
            pinned: false,
            closed: true,
            last_write_ms: 40,
        }
    );
    let (undo, rundo) = src.op(
        "main",
        Some(close),
        ViewOpKind::Undo { target: close },
        "human:a",
    );
    assert_eq!(
        mv(&mut h, rundo, undo, set(create), Some(close)).unwrap(),
        Moved::Moved { tip: undo }
    );
    let head = h.view_head("main").unwrap().unwrap();
    assert_eq!((head.head, head.closed), (undo, false));
    // every root stays: fsck, then a reindex that gives the same index
    h.check_holder().unwrap();
    let index = h.index_dump_for_tests().unwrap();
    h.reindex().unwrap();
    assert_eq!(h.index_dump_for_tests().unwrap(), index);
    h.check_holder().unwrap();
}

#[test]
fn scc1_two_moves_from_one_base_have_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let (a, ra) = src.land(Some(l1), "b-00002", "a");
    let (b, rb) = src.land(Some(l1), "b-00003", "b");
    let mut h = holder(dir.path(), "h");
    mv(&mut h, r1, l1, CanonMove::Seed, None).unwrap();
    // both checked against the same base
    let pa = h.reader().check_move_batch(ra, a).unwrap();
    let pb = h.reader().check_move_batch(rb, b).unwrap();
    assert_eq!(
        h.move_canon(&pa, &CanonMove::Extend, Some(l1), AT).unwrap(),
        Moved::Moved { tip: a }
    );
    // the loser's compare fails under the writer: no error, nothing written, the tip it found
    let before = state(&h);
    assert_eq!(
        h.move_canon(&pb, &CanonMove::Extend, Some(l1), AT).unwrap(),
        Moved::Behind { tip: Some(a) }
    );
    assert_eq!(state(&h), before);
    assert!(!h.reader().has_kind(kinds::LANDING, &b).unwrap());
    // a seed against a canon that is there is behind too
    assert_eq!(
        h.move_canon(&pb, &CanonMove::Seed, None, AT).unwrap(),
        Moved::Behind { tip: Some(a) }
    );
    assert_eq!(state(&h), before);
    // the loser goes on from the tip it was given: a force onto it wins
    assert_eq!(
        h.move_canon(&pb, &CanonMove::Force, Some(a), AT).unwrap(),
        Moved::Moved { tip: b }
    );
    h.check_holder().unwrap();
}

#[test]
fn scc1_move_chain_refusal_reasons_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let (l2, r2) = src.land(Some(l1), "b-00002", "two");
    let (f1, rf1) = src.land(None, "b-00004", "other");
    let mut h = holder(dir.path(), "h");
    h.write(cat(&[&r1, &rf1])).unwrap();
    // seed: a stored landing whose prev the holder does not hold (an upload history cut short)
    let orphan = {
        let rec = landing_record(
            src.s.reader().landing(&l1).unwrap().proposal,
            Some(Hash([9; 32])),
            src.s.reader().landing(&l1).unwrap().state,
            &[],
        );
        h.put(kinds::LANDING, &rec).unwrap()
    };
    let before = state(&h);
    assert_eq!(
        refused(mv(&mut h, vec![], orphan, CanonMove::Seed, None)),
        SEED_REASON
    );
    assert_eq!(state(&h), before);
    // F8: a pushed landing without its delta
    let no_delta: Records = r2
        .iter()
        .filter(|(k, _)| codec::logical_kind(*k) != kinds::SNAPSHOT_DELTA)
        .cloned()
        .collect();
    let text = match h.reader().check_move_batch(no_delta, l2) {
        Err(StoreError::Refused(m)) => m,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        text,
        format!("landing {l2}: expected exactly one snapshot delta")
    );
    mv(&mut h, vec![], l1, CanonMove::Seed, None).unwrap();
    // extend: a chain that does not hold the tip
    assert_eq!(
        refused(mv(&mut h, vec![], f1, CanonMove::Extend, Some(l1))),
        hub_canon::extend_reason(&l1)
    );
    // force: a chain that holds the tip
    let (l3, r3) = src.land(Some(l1), "b-00003", "three");
    assert_eq!(
        refused(mv(&mut h, r3.clone(), l3, CanonMove::Force, Some(l1))),
        hub_canon::force_reason(&l1)
    );
    // hold: a chain with no landing of canon
    assert_eq!(
        refused(mv(&mut h, vec![], f1, CanonMove::Hold, Some(l1))),
        HOLD_REASON
    );
    // the compare comes first: a stale expected tip is behind, whatever the chain
    let before = state(&h);
    assert_eq!(
        mv(&mut h, vec![], f1, CanonMove::Extend, Some(f1)).unwrap(),
        Moved::Behind { tip: Some(l1) }
    );
    assert_eq!(state(&h), before);
    // views: the hub's head is not held, and a root that is not the view's
    let op = |src: &mut Src, prev, op, actor: &str| src.op("main", prev, op, actor);
    let create_op = || ViewOpKind::Create {
        base: None,
        owner: None,
        pinned: false,
    };
    let (create, rc) = op(&mut src, None, create_op(), "human:a");
    let (close, rclose) = op(
        &mut src,
        Some(create),
        ViewOpKind::Close { reason: "x".into() },
        "human:a",
    );
    let (own, rown) = op(
        &mut src,
        Some(create),
        ViewOpKind::Own { owner: None },
        "human:a",
    );
    let (other, rother) = op(&mut src, None, create_op(), "human:b");
    let set = |root| CanonMove::SetViewHead {
        name: "main".into(),
        root,
    };
    mv(&mut h, cat(&[&rc, &rclose]), close, set(create), None).unwrap();
    let before = state(&h);
    assert_eq!(
        refused(mv(&mut h, rown, own, set(create), Some(close))),
        hub_canon::view_head_reason(&close)
    );
    assert_eq!(
        refused(mv(&mut h, rother.clone(), other, set(create), Some(close))),
        hub_canon::view_root_reason(&other, &create, "main")
    );
    assert_eq!(
        refused(mv(&mut h, rother, other, set(other), Some(close))),
        hub_canon::view_root_reason(&other, &create, "main")
    );
    assert_eq!(state(&h), before);
    // a view push whose expected head is stale is behind
    assert_eq!(
        mv(&mut h, vec![], close, set(create), None).unwrap(),
        Moved::Behind { tip: Some(close) }
    );
    // every refusal is E_BAD_INPUT at the engine (pinned in the QA suite); here: `Refused`
    let _ = r1;
    let _ = l2;
}

#[test]
fn cra9_hold_with_no_tip_on_an_empty_canon_keeps_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let (l2, r2) = src.land(Some(l1), "b-00002", "two");
    let mut h = holder(dir.path(), "h");
    // a chain that does not reach its first landing is refused as a seed is, with nothing written:
    // a stored landing whose prev the holder does not hold
    h.write(r1.clone()).unwrap();
    let orphan = {
        let rec = landing_record(
            src.s.reader().landing(&l1).unwrap().proposal,
            Some(Hash([9; 32])),
            src.s.reader().landing(&l1).unwrap().state,
            &[],
        );
        h.put(kinds::LANDING, &rec).unwrap()
    };
    let before = state(&h);
    assert_eq!(
        refused(mv(&mut h, vec![], orphan, CanonMove::Hold, None)),
        SEED_REASON
    );
    assert_eq!(state(&h), before);
    // the pushed chain from its first landing: only held/<last landing> is written
    assert_eq!(
        mv(&mut h, cat(&[&r1, &r2]), l2, CanonMove::Hold, None).unwrap(),
        Moved::Moved { tip: l2 }
    );
    assert_eq!(h.canon_head().unwrap(), None);
    assert_eq!(h.reader().get_ref(&held_ref(&l2)).unwrap(), Some(vec![]));
    assert_eq!(h.reader().get_ref(CANON_REF).unwrap(), None);
    assert!(has_hub(&h));
    h.check_holder().unwrap();
}

#[test]
fn cra9_hold_with_no_tip_on_a_canon_with_a_tip_is_behind() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let (l2, r2) = src.land(Some(l1), "b-00002", "two");
    let mut h = holder(dir.path(), "h");
    mv(&mut h, r1, l1, CanonMove::Seed, None).unwrap();
    // the compare fails as a stale tip does: nothing written, canon's tip returned
    let before = state(&h);
    assert_eq!(
        mv(&mut h, r2, l2, CanonMove::Hold, None).unwrap(),
        Moved::Behind { tip: Some(l1) }
    );
    assert_eq!(state(&h), before);
    assert_eq!(h.reader().get_ref(&held_ref(&l2)).unwrap(), None);
}

#[test]
fn cra9_seed_from_the_stored_held_head_lands_it_into_the_empty_canon() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let (l2, r2) = src.land(Some(l1), "b-00002", "two");
    let mut h = holder(dir.path(), "h");
    mv(&mut h, cat(&[&r1, &r2]), l2, CanonMove::Hold, None).unwrap();
    // a stored source: no records, the held head the holder stores
    assert_eq!(
        mv(&mut h, vec![], l2, CanonMove::Seed, None).unwrap(),
        Moved::Moved { tip: l2 }
    );
    assert_eq!(h.canon_head().unwrap(), Some(l2));
    assert_eq!(h.reader().get_ref(&held_ref(&l2)).unwrap(), Some(vec![]));
    h.check_holder().unwrap();
    let index = h.index_dump_for_tests().unwrap();
    h.reindex().unwrap();
    assert_eq!(h.index_dump_for_tests().unwrap(), index);
}

// ---------------------------------------------------------------------------------------------
// FAC-1339 item 2: a move batch refuses a pushed chain that breaks the chain rules

/// A change that no landing carries, stored in `src` and returned with its frames.
fn unlanded(src: &mut Src) -> (Hash, Records) {
    let mut id = Hash([0; 32]);
    let recs = src.capture(|src| {
        let b = block("b-09999", "never landed");
        src.s.put(kinds::BLOCK, &b).unwrap();
        let c = change(vec![Op::Create { block: b }], vec![], "never landed");
        id = src.s.put(kinds::CHANGE, &c).unwrap();
    });
    (id, recs)
}

/// A landing on `prev` whose change depends on a change that no landing carries: the landing,
/// the frames that push it and the chain rules' text for a push of it.
fn broken(src: &mut Src, prev: Hash) -> (Hash, Records, String) {
    let (u, ru) = unlanded(src);
    let (l, rl) = src.land_with(Some(prev), "b-00009", "broken", &[u], &[]);
    let c = src.s.reader().landing(&l).unwrap().changes[0];
    let text = format!(
        "landing:{l}: change {c} of landing {l} depends on {u}, which is not landed at or before it"
    );
    (l, cat(&[&ru, &rl]), text)
}

/// The move is refused as a pushed chain that breaks the chain rules, with `text`, and `s`
/// writes nothing.
fn assert_broken_chain(
    s: &mut Store,
    records: Records,
    head: Hash,
    m: CanonMove,
    expected: Option<Hash>,
    text: &str,
) {
    let before = (state(s), s.index_dump_for_tests().unwrap());
    let got = mv(s, records, head, m, expected);
    let e = got.expect_err("the push is refused");
    assert_eq!(format!("{e:?}"), format!("ChainRules({text:?})"));
    assert_eq!((state(s), s.index_dump_for_tests().unwrap()), before);
}

/// M6: canon that already holds a broken landing is repaired by a force to a good chain. The
/// stored head is seeded before its bad change is stored, as no check reads a change that the
/// holder lacks; the move brings no record.
#[test]
fn fac1339_m6_a_force_from_a_broken_canon_to_a_good_chain_moves() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let (bad, rbad, _) = broken(&mut src, l1);
    let (good, rgood) = src.land(Some(l1), "b-00002", "good");
    let mut h = holder(dir.path(), "h");
    let c = src.s.reader().landing(&bad).unwrap().changes[0];
    let (change, rest): (Records, Records) = cat(&[&r1, &rbad])
        .into_iter()
        .partition(|(_, p)| Hash::of(p) == c);
    h.write(rest).unwrap();
    assert_eq!(
        mv(&mut h, vec![], bad, CanonMove::Seed, None).unwrap(),
        Moved::Moved { tip: bad }
    );
    h.write(change).unwrap();
    let damage = h.reader().check_holder().unwrap_err().to_string();
    assert!(damage.contains("depends on"), "{damage}");
    assert_eq!(
        mv(&mut h, rgood, good, CanonMove::Force, Some(bad)).unwrap(),
        Moved::Moved { tip: good }
    );
    h.check_holder().unwrap();
}

/// M8, pins: a chain that does not reach its first landing is not checked, so each move keeps
/// D-47HVF's reason; and a batch that is refused today keeps that refusal.
#[test]
fn fac1339_m8_a_refusal_of_today_stays_the_same_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l0, r0) = src.land(None, "b-00001", "zero");
    let (l1, r1) = src.land(Some(l0), "b-00002", "one");
    let (bad, rbad, _) = broken(&mut src, l1);
    let (other, rother) = src.land(None, "b-00003", "other");
    let mut h = holder(dir.path(), "h");
    // the holder stores `l1` and lacks the landing before it
    let cut: Records = r0
        .iter()
        .filter(|(k, _)| codec::logical_kind(*k) != kinds::LANDING)
        .cloned()
        .collect();
    h.write(cat(&[&cut, &r1])).unwrap();
    let check = |h: &mut Store, m, expected| {
        let before = state(h);
        let text = refused(mv(h, rbad.clone(), bad, m, expected));
        assert_eq!(state(h), before);
        text
    };
    assert_eq!(check(&mut h, CanonMove::Seed, None), SEED_REASON);
    assert_eq!(check(&mut h, CanonMove::Hold, None), SEED_REASON);
    mv(&mut h, rother, other, CanonMove::Seed, None).unwrap();
    assert_eq!(
        check(&mut h, CanonMove::Extend, Some(other)),
        hub_canon::extend_reason(&other)
    );
    assert_eq!(check(&mut h, CanonMove::Force, Some(other)), SEED_REASON);
    assert_eq!(check(&mut h, CanonMove::Hold, Some(other)), HOLD_REASON);
    // a batch refusal comes before the chain rules: a pushed landing without its delta
    let mut whole = holder(dir.path(), "whole");
    mv(&mut whole, cat(&[&r0, &r1]), l1, CanonMove::Seed, None).unwrap();
    let no_delta: Records = rbad
        .iter()
        .filter(|(k, _)| codec::logical_kind(*k) != kinds::SNAPSHOT_DELTA)
        .cloned()
        .collect();
    assert_eq!(
        refused(mv(&mut whole, no_delta, bad, CanonMove::Extend, Some(l1))),
        format!("landing {bad}: expected exactly one snapshot delta")
    );
}

/// The batch check knows no move: a broken chain that reaches its first landing is refused by
/// the chain rules also where the move's own rule would refuse it.
#[test]
fn fac1339_m8_a_whole_broken_chain_is_refused_whatever_the_move() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let (bad, rbad, text) = broken(&mut src, l1);
    let (other, rother) = src.land(None, "b-00003", "other");
    let mut h = holder(dir.path(), "h");
    mv(&mut h, rother, other, CanonMove::Seed, None).unwrap();
    let records = cat(&[&r1, &rbad]);
    assert_broken_chain(&mut h, records, bad, CanonMove::Extend, Some(other), &text);
}

#[test]
fn fac1339_m10_a_change_that_lands_twice_in_the_pushed_chain_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut src = Src::new(dir.path(), "src");
    let (l1, r1) = src.land(None, "b-00001", "one");
    let c1 = src.s.reader().landing(&l1).unwrap().changes[0];
    let (l2, r2) = src.land_with(Some(l1), "b-00002", "two", &[], &[c1]);
    let mut h = holder(dir.path(), "h");
    mv(&mut h, r1, l1, CanonMove::Seed, None).unwrap();
    let text = format!("landing:{l2}: change {c1} lands in landing {l2} and in landing {l1}");
    assert_broken_chain(&mut h, r2, l2, CanonMove::Extend, Some(l1), &text);
    h.check_holder().unwrap();
}
