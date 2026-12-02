//! A prepared hub move read as an overlay (D-ZNZZK "The reads"): a reader with the overlay of a
//! `prepare_move` reads every index table, every ref and every object of the move as the holder
//! reads them once the move is applied, and writes nothing. A reader without one reads as
//! before. An overlay sits on the index it was prepared over: a reader whose index moved since
//! refuses it.
//!
//! The pushed objects are built in a scratch holder (`Src`) by hand, as the move_prepare tests
//! build them, and copied frame by frame into a move batch.
use rdy_model::*;
use rdy_store::hub_canon::{CanonMove, Moved, PreparedMove};
use rdy_store::index::IndexTables;
use rdy_store::overlay_reader::MoveOverlay;
use rdy_store::segment::Location;
use rdy_store::{Store, StoreError, StoreReader, codec, kinds};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// The writer's clock of every move here (injected).
const AT: i64 = 1_700_000_000_123;

type Records = Vec<(u8, Vec<u8>)>;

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

fn holder(dir: &Path) -> Store {
    Store::create_holder(dir, RepoId([7; 16])).unwrap()
}

/// A scratch holder whose writes are pushed: each step's new frames are one move batch.
struct Src {
    s: Store,
    /// The blocks of each landing's state.
    states: BTreeMap<Hash, Vec<Block>>,
}

impl Src {
    fn new(dir: &Path) -> Src {
        Src {
            s: holder(&dir.join("src")),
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

    /// Writes one landing that creates block `id` on `prev`, tagged `tag` when one is given:
    /// the block, the change, the snapshot, the proposal, the landing, its delta and the tag.
    fn put_landing(&mut self, prev: Option<Hash>, id: &str, tag: Option<&str>) -> Hash {
        let body = tag.unwrap_or(id);
        let b = block(id, body);
        let s = &mut self.s;
        s.put(kinds::BLOCK, &b).unwrap();
        let deps = prev
            .map(|p| s.reader().landing(&p).unwrap().changes)
            .unwrap_or_default();
        let c = s
            .put(
                kinds::CHANGE,
                &Change {
                    view: "work".into(),
                    ops: vec![Op::Create { block: b.clone() }],
                    deps,
                    provenance: prov(1),
                    justification: None,
                    message: body.into(),
                    links: ChangeLinks::default(),
                    read_identity: None,
                },
            )
            .unwrap();
        let mut blocks = prev.map(|p| self.states[&p].clone()).unwrap_or_default();
        blocks.push(b);
        let state = StateSnapshot {
            blocks: blocks
                .iter()
                .map(|b| (b.id.clone(), b.version_hash()))
                .collect(),
        };
        let state = self.s.put(kinds::SNAPSHOT, &state).unwrap();
        let proposal = Proposal {
            stable: None,
            prev: None,
            title: body.into(),
            view: "work".into(),
            changes: vec![c],
            alternative: None,
            provenance: prov(2),
            canon_at: prev,
            summary: None,
        };
        let proposal = self.s.put(kinds::PROPOSAL, &proposal).unwrap();
        let rec = LandingRecord {
            proposal,
            prev,
            state,
            approved_by: prov(3),
            changes: vec![c],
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
        };
        let landing = self.s.put_landing_for_tests(&rec).unwrap();
        self.states.insert(landing, blocks);
        if let Some(tag) = tag {
            let t = Tag {
                name: tag.into(),
                landing,
                message: None,
                tagged_by: prov(4),
            };
            self.s.put(kinds::TAG, &t).unwrap();
        }
        landing
    }

    /// Lands one tagged change that creates block `id` on `prev`: the landing and its frames.
    fn land(&mut self, prev: Option<Hash>, id: &str, tag: &str) -> (Hash, Records) {
        let mut landing = Hash([0; 32]);
        let recs = self.capture(|src| landing = src.put_landing(prev, id, Some(tag)));
        (landing, recs)
    }

    /// A chain of `n` untagged landings from the first, written in one held batch: its tip and
    /// its frames.
    fn chain(&mut self, n: usize, prefix: &str) -> (Hash, Records) {
        let mut tip = None;
        let recs = self.capture(|src| {
            src.s.set_held(true).unwrap();
            for i in 0..n {
                tip = Some(src.put_landing(tip, &format!("b-{prefix}{i:04}"), None));
            }
            src.s.set_held(false).unwrap();
        });
        (tip.expect("a chain of one landing or more"), recs)
    }
}

/// The pushes of every case: a tagged first landing, a tagged landing on it, and a tagged
/// landing of another chain.
struct Pushes {
    l1: Hash,
    r1: Records,
    l2: Hash,
    r2: Records,
    m1: Hash,
    rm: Records,
}

fn pushes(dir: &Path) -> Pushes {
    let mut src = Src::new(dir);
    let (l1, r1) = src.land(None, "b-00001", "v1.0.0");
    let (l2, r2) = src.land(Some(l1), "b-00002", "v2.0.0");
    let (m1, rm) = src.land(None, "b-00003", "v3.0.0");
    Pushes {
        l1,
        r1,
        l2,
        r2,
        m1,
        rm,
    }
}

/// One move of a case: the push, its head, the move and the tip it expects.
struct Case {
    records: Records,
    head: Hash,
    mv: CanonMove,
    expected: Option<Hash>,
}

/// The holder each case starts from, at `dir`, and the case's move: a seed onto an empty
/// holder; an extend and a force onto a tagged canon; and a push from a held chain (an extend
/// to a head the holder holds). The holder is closed.
fn base(p: &Pushes, dir: &Path, name: &str) -> Case {
    let mut h = holder(dir);
    let seed = |h: &mut Store| {
        let b = h.reader().check_move_batch(p.r1.clone(), p.l1).unwrap();
        let m = h.move_canon(&b, &CanonMove::Seed, None, AT).unwrap();
        assert_eq!(m, Moved::Moved { tip: p.l1 });
        assert!(h.get_ref("tag/v1.0.0").unwrap().is_some(), "a tagged base");
    };
    let case = match name {
        "seed" => Case {
            records: p.r1.clone(),
            head: p.l1,
            mv: CanonMove::Seed,
            expected: None,
        },
        "extend" => {
            seed(&mut h);
            Case {
                records: p.r2.clone(),
                head: p.l2,
                mv: CanonMove::Extend,
                expected: Some(p.l1),
            }
        }
        "force" => {
            seed(&mut h);
            Case {
                records: p.rm.clone(),
                head: p.m1,
                mv: CanonMove::Force,
                expected: Some(p.l1),
            }
        }
        "held" => {
            seed(&mut h);
            let b = h.reader().check_move_batch(p.r2.clone(), p.l2).unwrap();
            let m = h.move_canon(&b, &CanonMove::Hold, Some(p.l1), AT).unwrap();
            assert_eq!(m, Moved::Moved { tip: p.l2 });
            Case {
                records: vec![],
                head: p.l2,
                mv: CanonMove::Extend,
                expected: Some(p.l1),
            }
        }
        other => panic!("no case {other}"),
    };
    drop(h);
    case
}

/// A copy of the closed store at `from`, at `to`.
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

const CASES: [&str; 4] = ["seed", "extend", "force", "held"];

/// Prepares `case` over a reader of `s`, as a hub check does.
fn prepare(s: &Store, case: &Case) -> PreparedMove {
    let batch = s
        .reader()
        .check_move_batch(case.records.clone(), case.head)
        .unwrap();
    s.reader()
        .prepare_move(&batch, &case.mv, case.expected, AT)
        .unwrap()
}

/// A frame of the log as a walk reads it: its place, raw kind, hash, payload and the place
/// after it.
type Frame = (Location, u8, Hash, Vec<u8>, Location);

/// What a reader reads: every index table's full range, every ref, canon and its landing, and
/// the frames of the log in `from..upto`.
#[derive(Debug, PartialEq)]
struct Reads {
    tables: IndexTables,
    refs: Vec<(String, Vec<u8>)>,
    canon: Option<Hash>,
    landing: Option<LandingRecord>,
    frames: Vec<Frame>,
}

fn reads(r: &StoreReader, from: Location, upto: Location) -> Reads {
    let canon = r.canon_head().unwrap();
    let mut frames = vec![];
    r.for_each_frame_from(from, upto, |at, raw, h, payload, next| {
        frames.push((at, raw, h, payload.to_vec(), next));
        Ok(())
    })
    .unwrap();
    Reads {
        tables: r.index_tables_for_tests().unwrap(),
        refs: r.refs_with_prefix("").unwrap(),
        canon,
        landing: canon.map(|c| r.landing(&c).unwrap()),
        frames,
    }
}

/// What a reader reads of one object: its first frame, its frame by logical kind, and its
/// stored length; each as its error's text when the read fails.
type ObjectReads = (
    Result<(u8, Vec<u8>), String>,
    Result<(u8, Vec<u8>), String>,
    Result<u64, String>,
);

fn object(r: &StoreReader, kind: u8, h: &Hash) -> ObjectReads {
    (
        r.get_raw(h).map_err(|e| e.to_string()),
        r.get_kind_raw(kind, h).map_err(|e| e.to_string()),
        r.stored_len(kind, h).map_err(|e| e.to_string()),
    )
}

#[test]
fn r6504_overlay_reads_equal_the_moved_store() {
    let dir = tempfile::tempdir().unwrap();
    let p = pushes(dir.path());
    for name in CASES {
        let a = dir.path().join(format!("{name}-a"));
        let b = dir.path().join(format!("{name}-b"));
        let case = base(&p, &a, name);
        copy_dir(&a, &b);
        // the copy moves
        let mut sb = Store::open(&b).unwrap();
        let moved = sb.apply_move(prepare(&sb, &case)).unwrap();
        assert_eq!(moved, Moved::Moved { tip: case.head }, "{name}");
        // the original reads the same move as an overlay
        let sa = Store::open(&a).unwrap();
        let live = sa.log_end();
        let tables = sa.reader().index_tables_for_tests().unwrap();
        let prepared = prepare(&sa, &case);
        assert!(prepared.overlay_ready(), "{name}");
        let overlay = Arc::new(MoveOverlay::of(&prepared).unwrap());
        assert_eq!(overlay.checked_at(), live, "{name}");
        assert_eq!(
            overlay.end(),
            sb.log_end(),
            "{name}: the overlay ends where the move does"
        );
        let r = sa.reader().with_overlay(Arc::clone(&overlay)).unwrap();
        // every table, every ref, canon, and the log from the live end on
        let from = Location {
            segment: 0,
            offset: 0,
        };
        assert_eq!(
            reads(&r, from, sb.log_end()),
            reads(&sb.reader(), from, sb.log_end()),
            "{name}"
        );
        // every object of the move
        let frames = prepared.frames();
        assert!(!frames.is_empty(), "{name}");
        for f in &frames {
            let kind = f.logical_kind();
            assert_eq!(
                object(&r, kind, &f.hash()),
                object(&sb.reader(), kind, &f.hash()),
                "{name}: object {}",
                f.hash()
            );
            assert!(object(&r, kind, &f.hash()).0.is_ok(), "{name}");
        }
        // the overlay reader wrote nothing
        drop(r);
        assert_eq!(sa.log_end(), live, "{name}");
        assert_eq!(
            sa.reader().index_tables_for_tests().unwrap(),
            tables,
            "{name}: the original's index is as it was"
        );
    }
}

#[test]
fn r6504_a_reader_without_overlay_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let p = pushes(dir.path());
    for name in CASES {
        let a = dir.path().join(format!("{name}-a"));
        let b = dir.path().join(format!("{name}-b"));
        let case = base(&p, &a, name);
        // an untouched copy: no overlay is ever read over it
        copy_dir(&a, &b);
        let sb = Store::open(&b).unwrap();
        let sa = Store::open(&a).unwrap();
        let end = sa.log_end();
        let from = Location {
            segment: 0,
            offset: 0,
        };
        let held = sa.reader();
        let before = reads(&held, from, end);
        assert_eq!(before, reads(&sb.reader(), from, end), "{name}");
        // an overlay reader of the same store reads the move
        let prepared = prepare(&sa, &case);
        let overlay = Arc::new(MoveOverlay::of(&prepared).unwrap());
        let r = sa.reader().with_overlay(overlay).unwrap();
        assert_ne!(reads(&r, from, end).tables, before.tables, "{name}");
        // a reader without it, held from before or taken now, reads as before
        assert_eq!(reads(&held, from, end), before, "{name}");
        assert_eq!(reads(&sa.reader(), from, end), before, "{name}");
        for f in prepared.frames() {
            let kind = f.logical_kind();
            assert_eq!(
                object(&sa.reader(), kind, &f.hash()),
                object(&sb.reader(), kind, &f.hash()),
                "{name}: object {}",
                f.hash()
            );
        }
        drop(r);
        assert_eq!(reads(&sa.reader(), from, end), before, "{name}");
    }
}

/// A holder whose canon is a chain of `n` landings, at `dir`, and its tip, with the push of one
/// tagged landing on that tip and the push's head.
fn chained(dir: &Path, n: usize) -> (Store, Hash, Records, Hash) {
    let mut src = Src::new(dir);
    let (tip, chain) = src.chain(n, "1");
    let (head, push) = src.land(Some(tip), "b-20001", "v9.0.0");
    let mut h = holder(&dir.join("holder"));
    let b = h.reader().check_move_batch(chain, tip).unwrap();
    assert_eq!(
        h.move_canon(&b, &CanonMove::Seed, None, AT).unwrap(),
        Moved::Moved { tip }
    );
    (h, tip, push, head)
}

/// The overlay of `records` with head `head` moved onto `s` by `mv`, expecting `expected`.
fn overlay_of(
    s: &Store,
    records: &Records,
    head: Hash,
    mv: CanonMove,
    expected: Option<Hash>,
) -> MoveOverlay {
    let case = Case {
        records: records.clone(),
        head,
        mv,
        expected,
    };
    MoveOverlay::of(&prepare(s, &case)).unwrap()
}

#[test]
fn r6504_overlay_size_follows_the_push() {
    let dir = tempfile::tempdir().unwrap();
    // the force's push: one tagged landing of another chain, the same for every holder
    let mut other = Src::new(&dir.path().join("other"));
    let (m1, rm) = other.land(None, "b-30001", "v8.0.0");
    // the force's push alone: its rows onto an empty holder
    let empty = holder(&dir.path().join("empty"));
    let pushed = overlay_of(&empty, &rm, m1, CanonMove::Seed, None).row_count();
    let mut extends = vec![];
    for n in [10, 1_000] {
        let (h, tip, push, head) = chained(&dir.path().join(format!("n{n}")), n);
        let extend = overlay_of(&h, &push, head, CanonMove::Extend, Some(tip));
        extends.push(extend.row_count());
        let force = Arc::new(overlay_of(&h, &rm, m1, CanonMove::Force, Some(tip)));
        // the rows of canon's chain after the force: its landed rows
        let landed = h
            .reader()
            .with_overlay(Arc::clone(&force))
            .unwrap()
            .index_tables_for_tests()
            .unwrap()["landed"]
            .len();
        assert!(
            force.row_count() <= pushed + landed,
            "n = {n}: a force stages {} rows, more than the push's {pushed} and the chain's {landed}",
            force.row_count()
        );
    }
    assert_eq!(
        extends[0], extends[1],
        "an extend stages the same rows over 10 and 1,000 landings"
    );
}

#[test]
fn r6504_a_stale_overlay_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let p = pushes(dir.path());
    let a = dir.path().join("a");
    let case = base(&p, &a, "extend");
    let mut s = Store::open(&a).unwrap();
    let held = s.reader();
    let overlay = Arc::new(MoveOverlay::of(&prepare(&s, &case)).unwrap());
    // the overlay sits on the index as it is
    assert!(s.reader().with_overlay(Arc::clone(&overlay)).is_ok());
    // another take moves the index past the point the move was prepared at
    s.write(p.rm.clone()).unwrap();
    assert_ne!(s.log_end(), overlay.checked_at());
    for r in [held, s.reader()] {
        match r.with_overlay(Arc::clone(&overlay)) {
            Err(StoreError::Db(text)) => {
                assert!(text.contains("overlay"), "{text}");
            }
            Err(e) => panic!("a stale overlay is an internal refusal, not {e:?}"),
            Ok(_) => panic!("a stale overlay was read"),
        }
    }
}

#[test]
fn r6504_an_overlay_reader_is_send_and_sync() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<MoveOverlay>();
    send_sync::<StoreReader>();
}
