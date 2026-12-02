//! A hub move split into prepare and apply (D-ZNZZK "One computation, two uses"):
//! `prepare_move` computes the move's frames, refs and index rows over a reader and writes
//! nothing; `apply_move` writes exactly them, and prepares again when the holder moved since.
//! The staged index delta holds exactly the rows the apply changes.
//!
//! The pushed objects are built in a scratch holder (`Src`) by hand, as the hub canon tests
//! build them, and copied frame by frame into a move batch.
use rdy_model::*;
use rdy_store::hub_canon::{CanonMove, Moved, PreparedMove};
use rdy_store::index::{IndexDelta, IndexDump};
use rdy_store::segment::Location;
use rdy_store::{Store, codec, kinds};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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

    /// Lands one change that creates block `id` on `prev`, and tags the landing `tag`: the
    /// block, the change, the snapshot, the proposal, the landing, its delta and the tag.
    /// Returns the landing and the frames.
    fn land(&mut self, prev: Option<Hash>, id: &str, tag: &str) -> (Hash, Records) {
        let mut landing = Hash([0; 32]);
        let recs = self.capture(|src| {
            let b = block(id, tag);
            let s = &mut src.s;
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
                        message: tag.into(),
                        links: ChangeLinks::default(),
                        read_identity: None,
                    },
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
            let proposal = Proposal {
                stable: None,
                prev: None,
                title: tag.into(),
                view: "work".into(),
                changes: vec![c],
                alternative: None,
                provenance: prov(2),
                canon_at: prev,
                summary: None,
            };
            let proposal = src.s.put(kinds::PROPOSAL, &proposal).unwrap();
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
            landing = src.s.put_landing_for_tests(&rec).unwrap();
            src.states.insert(landing, blocks);
            let t = Tag {
                name: tag.into(),
                landing,
                message: None,
                tagged_by: prov(4),
            };
            src.s.put(kinds::TAG, &t).unwrap();
        });
        (landing, recs)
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
    name: &'static str,
    records: Records,
    head: Hash,
    mv: CanonMove,
    expected: Option<Hash>,
}

/// The holder each case starts from, at `dir`, and the case's move: a seed onto an empty
/// holder; an extend and a force onto a tagged canon; and a push from a held chain (an extend
/// to a head the holder holds). The holder is closed.
fn base(p: &Pushes, dir: &Path, name: &'static str) -> Case {
    let mut h = holder(dir);
    let seed = |h: &mut Store| {
        let b = h.reader().check_move_batch(p.r1.clone(), p.l1).unwrap();
        let m = h.move_canon(&b, &CanonMove::Seed, None, AT).unwrap();
        assert_eq!(m, Moved::Moved { tip: p.l1 });
        assert!(h.get_ref("tag/v1.0.0").unwrap().is_some(), "a tagged base");
    };
    let case = match name {
        "seed" => Case {
            name,
            records: p.r1.clone(),
            head: p.l1,
            mv: CanonMove::Seed,
            expected: None,
        },
        "extend" => {
            seed(&mut h);
            Case {
                name,
                records: p.r2.clone(),
                head: p.l2,
                mv: CanonMove::Extend,
                expected: Some(p.l1),
            }
        }
        "force" => {
            seed(&mut h);
            Case {
                name,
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
                name,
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

/// Each segment file of the store at `dir` with its bytes.
fn segments(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir.join("segments")).unwrap() {
        let p = entry.unwrap().path();
        out.insert(p.file_name().unwrap().into(), std::fs::read(&p).unwrap());
    }
    out
}

/// What a write would change: the log end, each segment's bytes, `FORMAT`, every ref and
/// every index table.
#[derive(Debug, PartialEq)]
struct Seen {
    end: Location,
    segments: BTreeMap<PathBuf, Vec<u8>>,
    format: Vec<u8>,
    refs: Vec<(String, Vec<u8>)>,
    index: IndexDump,
}

fn seen(s: &Store, dir: &Path) -> Seen {
    Seen {
        end: s.log_end(),
        segments: segments(dir),
        format: std::fs::read(dir.join("FORMAT")).unwrap(),
        refs: s.reader().refs_with_prefix("").unwrap(),
        index: s.index_dump_for_tests().unwrap(),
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

#[test]
fn r6502_prepare_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let p = pushes(dir.path());
    for name in ["seed", "extend", "force"] {
        let at = dir.path().join(name);
        let case = base(&p, &at, name);
        let s = Store::open(&at).unwrap();
        let before = seen(&s, &at);
        // over a reader, as a hub check, and over the store
        let prepared = prepare(&s, &case);
        assert!(prepared.overlay_ready(), "{}", case.name);
        assert!(!prepared.removes(), "{}", case.name);
        assert_eq!(prepared.outcome(), Moved::Moved { tip: case.head });
        assert_eq!(prepared.checked_at(), s.log_end(), "{}", case.name);
        let batch = s
            .reader()
            .check_move_batch(case.records.clone(), case.head)
            .unwrap();
        let again = s.prepare_move(&batch, &case.mv, case.expected, AT).unwrap();
        // every frame takes a place past the live end, in order
        let places: Vec<Location> = prepared.frames().iter().map(|f| f.at().unwrap()).collect();
        assert!(!places.is_empty(), "{}", case.name);
        assert!(places[0] >= s.log_end(), "{}", case.name);
        assert!(places.windows(2).all(|w| w[0] < w[1]), "{}", case.name);
        assert_eq!(
            again.frames().iter().map(|f| f.at()).collect::<Vec<_>>(),
            prepared.frames().iter().map(|f| f.at()).collect::<Vec<_>>(),
        );
        assert_eq!(seen(&s, &at), before, "{}: prepare wrote", case.name);
    }
}

#[test]
fn r6502_prepare_then_apply_equals_the_base_move() {
    let dir = tempfile::tempdir().unwrap();
    let p = pushes(dir.path());
    for name in CASES {
        let a = dir.path().join(format!("{name}-a"));
        let b = dir.path().join(format!("{name}-b"));
        let case = base(&p, &a, name);
        copy_dir(&a, &b);
        // the base sequence
        let mut sa = Store::open(&a).unwrap();
        let batch = sa
            .reader()
            .check_move_batch(case.records.clone(), case.head)
            .unwrap();
        let moved = sa.move_canon(&batch, &case.mv, case.expected, AT).unwrap();
        assert_eq!(moved, Moved::Moved { tip: case.head }, "{name}");
        // prepare over a reader, then apply
        let mut sb = Store::open(&b).unwrap();
        let prepared = prepare(&sb, &case);
        assert_eq!(sb.apply_move(prepared).unwrap(), moved, "{name}");
        assert_eq!(seen(&sb, &b), seen(&sa, &a), "{name}");
        // and the index the apply wrote is the one the log gives
        let applied = sb.index_dump_for_tests().unwrap();
        sb.reindex().unwrap();
        assert_eq!(sb.index_dump_for_tests().unwrap(), applied, "{name}");
    }
}

/// Every table of a dump, by its index name. `meta` holds only the first briefed change.
fn tables(d: &IndexDump) -> BTreeMap<&'static str, BTreeMap<Vec<u8>, Vec<u8>>> {
    let mut meta = BTreeMap::new();
    if let Some(v) = &d.first_briefed_change {
        meta.insert(b"first_briefed_change".to_vec(), v.clone());
    }
    BTreeMap::from([
        ("objects", d.objects.clone()),
        ("typed", d.typed.clone()),
        ("producers", d.producers.clone()),
        ("refs", d.refs.clone()),
        ("view_ops", d.view_ops.clone()),
        ("landed", d.landed.clone()),
        ("landing_carries", d.landing_carries.clone()),
        ("replays", d.replays.clone()),
        ("carriers", d.carriers.clone()),
        ("deleters", d.deleters.clone()),
        ("open_tensions", d.open_tensions.clone()),
        ("open_suspects", d.open_suspects.clone()),
        ("open_proposals", d.open_proposals.clone()),
        ("redaction_carriers", d.redaction_carriers.clone()),
        ("redaction_items", d.redaction_items.clone()),
        ("redaction_objects", d.redaction_objects.clone()),
        ("redaction_applied", d.redaction_applied.clone()),
        ("redaction_active", d.redaction_active.clone()),
        ("redaction_spans", d.redaction_spans.clone()),
        ("redaction_carried_at", d.redaction_carried_at.clone()),
        ("signatures", d.signatures.clone()),
        ("plan_seals", d.plan_seals.clone()),
        ("plan_decisions", d.plan_decisions.clone()),
        ("plan_deferrals", d.plan_deferrals.clone()),
        ("plan_proposals", d.plan_proposals.clone()),
        ("assessment_proposals", d.assessment_proposals.clone()),
        ("dispute_landings", d.dispute_landings.clone()),
        ("dispute_resolutions", d.dispute_resolutions.clone()),
        ("holder_counts", d.holder_counts.clone()),
        ("landing_depths", d.landing_depths.clone()),
        ("landing_waits", d.landing_waits.clone()),
        ("snapshot_deltas", d.snapshot_deltas.clone()),
        ("meta", meta),
    ])
}

/// A table's rows the delta sets, and the keys it removes.
type Rows = (BTreeMap<Vec<u8>, Vec<u8>>, Vec<Vec<u8>>);

fn staged(delta: &IndexDelta, table: &str) -> Rows {
    let sets = delta
        .sets(table)
        .map(|(k, v)| (k.to_vec(), v.to_vec()))
        .collect();
    let removes = delta.removes(table).map(<[u8]>::to_vec).collect();
    (sets, removes)
}

#[test]
fn r6502_staged_rows_equal_the_applied_rows() {
    let dir = tempfile::tempdir().unwrap();
    let p = pushes(dir.path());
    for name in CASES {
        let at = dir.path().join(name);
        let case = base(&p, &at, name);
        let mut s = Store::open(&at).unwrap();
        let prepared = prepare(&s, &case);
        let delta = prepared
            .delta()
            .expect("a move with no removal stages its rows");
        let delta = delta.clone();
        let before = tables(&s.index_dump_for_tests().unwrap());
        s.apply_move(prepared).unwrap();
        let after = tables(&s.index_dump_for_tests().unwrap());
        // no row of a table the move does not touch
        for t in delta.tables() {
            assert!(before.contains_key(t), "{name}: the delta names table {t}");
        }
        let mut count = 0;
        for (table, was) in &before {
            let now = &after[table];
            let got = staged(&delta, table);
            count += got.0.len() + got.1.len();
            if delta.cleared(table) {
                assert_eq!(&got.0, now, "{name}: {table} is the rebuilt table");
                assert!(got.1.is_empty(), "{name}: {table}");
                continue;
            }
            let sets: BTreeMap<Vec<u8>, Vec<u8>> = now
                .iter()
                .filter(|(k, v)| was.get(*k) != Some(*v))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let removes: Vec<Vec<u8>> = was
                .keys()
                .filter(|k| !now.contains_key(*k))
                .cloned()
                .collect();
            assert_eq!(got, (sets, removes), "{name}: {table}");
        }
        assert_eq!(delta.row_count(), count, "{name}");
        match name {
            "force" => assert!(delta.cleared("landed"), "a force rebuilds the landed rows"),
            _ => assert!(!delta.cleared("landed"), "{name} extends canon"),
        }
    }
}

#[test]
fn r6502_apply_rechecks_a_moved_store() {
    let dir = tempfile::tempdir().unwrap();
    let p = pushes(dir.path());
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    let case = base(&p, &a, "extend");
    copy_dir(&a, &b);
    let mut sa = Store::open(&a).unwrap();
    let prepared = prepare(&sa, &case);
    let checked_at = prepared.checked_at();
    // another take advances the holder's index past the prepared point
    let other = p.rm.clone();
    sa.write(other.clone()).unwrap();
    assert_ne!(sa.log_end(), checked_at);
    let moved = sa.apply_move(prepared).unwrap();
    assert_eq!(moved, Moved::Moved { tip: case.head });
    // a fresh move over the moved holder
    let mut sb = Store::open(&b).unwrap();
    sb.write(other).unwrap();
    let batch = sb
        .reader()
        .check_move_batch(case.records.clone(), case.head)
        .unwrap();
    assert_eq!(
        sb.move_canon(&batch, &case.mv, case.expected, AT).unwrap(),
        moved
    );
    assert_eq!(seen(&sa, &a), seen(&sb, &b));
}

#[test]
fn r6502_a_prepared_move_is_send_and_sync() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<PreparedMove>();
    send_sync::<IndexDelta>();
}
