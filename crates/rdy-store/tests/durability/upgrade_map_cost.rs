//! The cost of the span-mapping upgrade step's pass: on a legacy store it reads each source
//! byte a bounded number of times, so its work grows with the log's bytes, and its result (the
//! manifest, the receipt, the span map and the log) is the base pass's, byte for byte.
use rdy_model::*;
use rdy_store::compact::{self, PassWork};
use rdy_store::dedup::{self, SPANMAP_FILE};
use rdy_store::format::{self, REF_STORE_FEATURES, REF_UPGRADE};
use rdy_store::{Store, upgrade};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn prov(role: Role, at: i64) -> Provenance {
    Provenance {
        actor: "human:someone".into(),
        run: None,
        role,
        at_ms: at,
    }
}

fn block(id: &str, body: &str) -> Block {
    Block {
        id: BlockId::parse(id).unwrap(),
        block_type: "claim".into(),
        parent: None,
        order: "V".into(),
        fields: BTreeMap::new(),
        body: body.into(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

/// `n` bytes of text that repeat no 4,096-byte window, from `seed`.
fn text(n: usize, seed: u64) -> String {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            char::from(b'a' + (x % 26) as u8)
        })
        .collect()
}

/// Lands `ops` on canon through view `work`.
fn land(s: &mut Store, ops: Vec<Op>) {
    let change = Change {
        view: "work".into(),
        ops,
        deps: vec![],
        provenance: prov(Role::Writer, 1),
        justification: None,
        message: String::new(),
        links: ChangeLinks::default(),
        read_identity: None,
    };
    s.commit_to_view("work", change).unwrap();
    let p = s.propose("work", "next", prov(Role::Writer, 1)).unwrap();
    s.land(&p, prov(Role::Approver, 2)).unwrap();
}

/// A closed legacy store at `dir` of `landings` landings of the same recipe as the large
/// upgrade's: the first creates `entries` blocks (a count prime to 61), and each later one
/// changes one entry, so each
/// landing's SNAPSHOT repeats its predecessor's bytes but one entry. With `body`, each block's
/// body is that many bytes, so each CHANGE also copies its blocks' bytes.
fn chain(dir: &Path, landings: usize, entries: usize, body: usize) {
    let _legacy = format::legacy_writer_for_tests();
    let mut s = Store::create_legacy_for_tests(dir).unwrap();
    let body_of = |i: usize, round: usize| {
        if body == 0 {
            format!("entry {i} round {round}")
        } else {
            text(body, (round * entries + i) as u64)
        }
    };
    let mut held: Vec<Block> = (0..entries)
        .map(|i| block(&format!("b-{i:05}"), &body_of(i, 0)))
        .collect();
    land(
        &mut s,
        held.iter()
            .map(|b| Op::Create { block: b.clone() })
            .collect(),
    );
    for n in 1..landings {
        // a stride prime to the entry count spreads the changed entries over the whole
        // SNAPSHOT, so a short chain and a long one change entries alike
        let i = (n * 61) % entries;
        let next = block(&format!("b-{i:05}"), &body_of(i, n));
        let base = held[i].version_hash();
        land(
            &mut s,
            vec![Op::Update {
                base,
                block: next.clone(),
            }],
        );
        held[i] = next;
    }
    s.check_objects().unwrap();
    s.close().unwrap();
}

/// A copy of the closed store at `from`, at `<to>/s`.
fn copy_store(from: &Path, to: &Path) -> PathBuf {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let target = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy(&e.path(), &target);
            } else {
                std::fs::copy(e.path(), &target).unwrap();
            }
        }
    }
    let dir = to.join("s");
    copy(from, &dir);
    dir
}

/// What an upgrade leaves that this pass decides: the `FORMAT` manifest, the log's manifest and
/// receipt refs, the span map file and every segment file (its punched ranges included).
#[derive(Debug, PartialEq, Eq)]
struct Upgraded {
    format: Vec<u8>,
    features: Option<Vec<u8>>,
    receipt: Option<Vec<u8>>,
    span_map: Vec<u8>,
    segments: BTreeMap<String, Vec<u8>>,
    table: compact::MapTable,
}

/// Upgrades the closed legacy store at `dir` with the writer's open, the base pass's oracle
/// when `base`, and returns its result and the pass's work.
fn upgrade_with(dir: &Path, base: bool) -> (Upgraded, PassWork) {
    compact::base_pass_for_tests(base);
    let opened = Store::open(dir);
    compact::base_pass_for_tests(false);
    let mut s = opened.unwrap();
    let work = compact::last_pass_work();
    let table = compact::last_map_table();
    let features = s.get_ref(REF_STORE_FEATURES).unwrap();
    let receipt = s.get_ref(REF_UPGRADE).unwrap();
    upgrade::publish_checked(&mut s).unwrap();
    s.check_objects().unwrap();
    s.close().unwrap();
    let segments = std::fs::read_dir(dir.join("segments"))
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().into_string().unwrap(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    let out = Upgraded {
        format: std::fs::read(dir.join("FORMAT")).unwrap(),
        features,
        receipt,
        span_map: std::fs::read(dir.join(SPANMAP_FILE)).unwrap(),
        segments,
        table,
    };
    (out, work)
}

/// Upgrades two copies of the closed legacy store at `fixture`, one with the base pass and one
/// with this one, and requires equal results; returns the second's work.
fn same_as_base(fixture: &Path, what: &str) -> PassWork {
    let base_dir = tempfile::tempdir().unwrap();
    let this_dir = tempfile::tempdir().unwrap();
    let (base, base_work) = upgrade_with(&copy_store(fixture, base_dir.path()), true);
    let (this, work) = upgrade_with(&copy_store(fixture, this_dir.path()), false);
    assert!(base.features.is_some() && base.receipt.is_some(), "{what}");
    assert!(base_work.rows > 0, "{what}: the base pass mapped rows");
    assert_eq!(work.rows, base_work.rows, "{what}: the rows staged");
    assert_eq!(this.format, base.format, "{what}: FORMAT");
    assert_eq!(this.features, base.features, "{what}: the manifest");
    assert_eq!(this.receipt, base.receipt, "{what}: the receipt");
    assert_eq!(this.span_map, base.span_map, "{what}: the span map");
    assert_eq!(this.table, base.table, "{what}: the pass's byte table");
    assert!(this.segments == base.segments, "{what}: the segment files");
    work
}

#[test]
fn r67016_upgrade_map_result_equals_the_base() {
    let dir = tempfile::tempdir().unwrap();
    // SNAPSHOT runs alone: each landing's SNAPSHOT against its predecessor, whose own bytes are
    // mapped, so each run resolves through an earlier staged row
    let snapshots = dir.path().join("snapshots");
    chain(&snapshots, 40, 300, 0);
    same_as_base(&snapshots, "snapshots");

    // CHANGE runs beside SNAPSHOT runs: each CHANGE copies a block of 9,000 bytes
    let changes = dir.path().join("changes");
    chain(&changes, 12, 6, 9_000);
    same_as_base(&changes, "changes");

    // a map that fills in the middle of the pass: both passes stop at the same row
    let full = dir.path().join("full");
    chain(&full, 40, 300, 0);
    dedup::cap_rows_for_tests(Some(25));
    let base_dir = tempfile::tempdir().unwrap();
    let this_dir = tempfile::tempdir().unwrap();
    let (base, base_work) = upgrade_with(&copy_store(&full, base_dir.path()), true);
    let (this, work) = upgrade_with(&copy_store(&full, this_dir.path()), false);
    dedup::cap_rows_for_tests(None);
    assert!(base_work.rows > 0 && base_work.rows < 25, "{base_work:?}");
    assert_eq!(work.rows, base_work.rows, "full: the rows staged");
    assert_eq!(this, base, "full: the upgrade's result");
}

#[test]
fn r67016_map_pass_reads_grow_with_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut work = vec![];
    for landings in [50, 200] {
        let fixture = dir.path().join(format!("chain-{landings}"));
        chain(&fixture, landings, 300, 0);
        let copy = tempfile::tempdir().unwrap();
        let (_, w) = upgrade_with(&copy_store(&fixture, copy.path()), false);
        work.push(w);
    }
    let (small, large) = (work[0], work[1]);
    assert!(small.rows > 0, "{small:?}");
    // four times the landings: about four times the bytes, so linear work grows about four
    // times; a pass that rereads every staged row for each new one grows about sixteen times
    let within = |a: u64, b: u64| b * 2 <= a * 9;
    assert!(
        within(small.read_bytes, large.read_bytes),
        "frame bytes read: {small:?} then {large:?}"
    );
    assert!(
        within(small.frame_reads, large.frame_reads),
        "frames read: {small:?} then {large:?}"
    );
    assert!(
        within(small.rows.max(1), large.rows),
        "rows staged: {small:?} then {large:?}"
    );
    assert!(
        within(small.staged_reads.max(1), large.staged_reads),
        "staged rows read: {small:?} then {large:?}"
    );
}
