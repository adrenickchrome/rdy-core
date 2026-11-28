//! Frame reads by logical kind and the span map's staged tail: an authorized hole of an
//! encoding-1 CHANGE counts as checked while intact, the tail check after damage reads mapped
//! frames through the span map as every other read does, and a journal append cuts the rows a
//! failed longer append left past its own end.
use crate::carried_fixture::{framed_at, log_bytes, poke};
use crate::redaction_fixture::{
    FixtureOptions, Proof, RequestSpec, authorized_batch_fixture, segment_bytes,
};
use rdy_model::redaction::RedactTarget;
use rdy_model::*;
use rdy_store::codec;
use rdy_store::dedup::{self, MapEvent, MapOpen, SPANMAP_FILE, SpanMap};
use rdy_store::kinds;
use rdy_store::segment::seg_path;
use rdy_store::{Store, StoreError};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;

const HEADER: usize = 37;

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

fn change(ops: Vec<Op>) -> Change {
    Change {
        view: "work".into(),
        ops,
        deps: vec![],
        provenance: Provenance {
            actor: "agent:w".into(),
            run: Some("w1".into()),
            role: Role::Writer,
            at_ms: 10,
        },
        justification: None,
        message: String::new(),
        links: ChangeLinks::default(),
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

/// Commits one change that creates block `id` with `n` bytes of text from `seed`.
fn create(s: &mut Store, id: &str, n: usize, seed: u64) -> Hash {
    s.commit_to_view(
        "work",
        change(vec![Op::Create {
            block: block(id, &text(n, seed)),
        }]),
    )
    .unwrap()
}

/// Every frame header of a segment file: (offset, raw kind, hash, payload length).
fn headers(bytes: &[u8]) -> Vec<(u64, u8, Hash, u32)> {
    let mut out = vec![];
    let mut at = 0usize;
    while at + HEADER <= bytes.len() {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let hash = Hash(bytes[at + 5..at + HEADER].try_into().unwrap());
        out.push((at as u64, bytes[at + 4], hash, len));
        at += HEADER + len as usize;
    }
    assert_eq!(at, bytes.len(), "the file ends at a frame boundary");
    out
}

/// The data frames of a segment file from `from`, by header: (raw kind, payload).
fn items_from(bytes: &[u8], from: u64) -> Vec<(u8, Vec<u8>)> {
    headers(bytes)
        .into_iter()
        .filter(|(at, kind, _, _)| *at >= from && *kind != kinds::BATCH_COMMIT)
        .map(|(at, kind, _, len)| {
            let s = at as usize + HEADER;
            (kind, bytes[s..s + len as usize].to_vec())
        })
        .collect()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), target).unwrap();
        }
    }
}

/// The names of the quarantine files in the store at `dir` (its segments and its span map).
fn torn_files(dir: &Path) -> Vec<String> {
    let mut out = vec![];
    for d in [dir.to_path_buf(), dir.join("segments")] {
        for e in std::fs::read_dir(d).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            if name.contains(".torn-") {
                out.push(name);
            }
        }
    }
    out
}

/// Each segment file's name and length.
fn lengths(files: &BTreeMap<String, Vec<u8>>) -> Vec<(String, usize)> {
    files.iter().map(|(k, v)| (k.clone(), v.len())).collect()
}

fn clear_hooks() {
    dedup::on_map_event(None);
    dedup::cap_rows_for_tests(None);
    dedup::fail_set_len_for_tests(false);
}

/// Records every map step of this thread by name; the step named `fail` fails.
fn steps(fail: Option<&'static str>) -> Rc<RefCell<Vec<&'static str>>> {
    let log = Rc::new(RefCell::new(vec![]));
    let l = log.clone();
    dedup::on_map_event(Some(Box::new(move |e: &MapEvent| {
        let name = match e {
            MapEvent::Append { .. } => "append",
            MapEvent::Sync => "sync",
            MapEvent::Publish => "publish",
            MapEvent::Punch(_) => "punch",
            MapEvent::Scan => "scan",
            MapEvent::Threshold => "threshold",
            MapEvent::Received => "received",
        };
        l.borrow_mut().push(name);
        if Some(name) == fail {
            return Err(std::io::Error::other("injected"));
        }
        Ok(())
    })));
    log
}

/// A pass's steps that published its rows: the scan, one append, one sync and the publish,
/// then only punches.
fn assert_published(steps: &[&str]) {
    assert_eq!(
        steps[..4],
        ["scan", "append", "sync", "publish"],
        "{steps:?}"
    );
    assert!(steps[4..].iter().all(|s| *s == "punch"), "{steps:?}");
}

/// The byte length of the journal row at `at` of span map bytes `bytes`.
fn row_len(bytes: &[u8], at: usize) -> usize {
    4 + u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize + 32
}

/// An authorized removal's encoding-1 CHANGE frame is intact before the live apply erases it:
/// the erasure reads it by its logical kind and counts it with the block frame as a checked
/// payload.
#[test]
fn r6208_versioned_change_counts_as_checked() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("s");
    let a = block("b-00001", "canary alpha secret");
    let b = block("b-00002", "bravo stays");
    let c1 = {
        let mut s = Store::create(&base).unwrap();
        s.commit_to_view(
            "work",
            change(vec![
                Op::Create { block: a.clone() },
                Op::Create { block: b.clone() },
            ]),
        )
        .unwrap()
    };
    // the whole fixture in `full`, then its landing batch split off to seal through the live
    // writer of `prep`
    let full = dir.path().join("full");
    copy_dir(&base, &full);
    let fixture = authorized_batch_fixture(
        &full,
        &[RequestSpec::new(
            "work",
            vec![RedactTarget::Version {
                id: a.id.clone(),
                version: a.version_hash(),
            }],
        )],
        &FixtureOptions::approved(Proof::local_human()),
    );
    let start = fixture.landing_start.unwrap();
    let name = format!("seg-{:06}.log", start.segment);
    let bytes = segment_bytes(&full);
    let items = items_from(&bytes[&name], start.offset);
    let prep = dir.path().join("prep");
    copy_dir(&full, &prep);
    std::fs::OpenOptions::new()
        .write(true)
        .open(prep.join("segments").join(&name))
        .unwrap()
        .set_len(start.offset)
        .unwrap();
    let spans = fixture.requests[0].draft.request.manifest.spans.clone();
    let mut kinds_of: Vec<(u8, Hash)> = spans
        .iter()
        .map(|sp| (sp.kind, sp.hash))
        .collect::<Vec<_>>();
    kinds_of.sort();
    let mut want = vec![(kinds::BLOCK, a.version_hash()), (kinds::CHANGE, c1)];
    want.sort();
    assert_eq!(kinds_of, want, "the block frame and its producer's frame");
    // the CHANGE frame is stored in encoding 1: its raw kind is not its logical kind
    let change_span = spans.iter().find(|sp| sp.kind == kinds::CHANGE).unwrap();
    let seg = &bytes[&format!("seg-{:06}.log", change_span.place.segment)];
    let raw = seg[change_span.place.offset as usize + 4];
    assert_eq!(codec::logical_kind(raw), kinds::CHANGE);
    assert_ne!(raw, kinds::CHANGE, "an encoding-1 CHANGE");

    let mut s = Store::open(&prep).unwrap();
    let counts = s.seal_redaction_batch_for_tests(items).unwrap();
    assert_eq!(
        (counts.frames, counts.checked_payloads),
        (2, 2),
        "both intact payloads were hashed before the erasure"
    );
    // the erasure finished: nothing is left to check
    assert_eq!(s.finish_redactions().unwrap().checked_payloads, 0);
}

/// Damage in a batch that a mapped batch follows: the tail check reads the mapped CHANGE
/// through the span map, finds the acknowledged batch behind the damage and refuses, cutting
/// nothing; the segment and span map bytes stay as they were and no quarantine file appears.
#[test]
fn r6208_tail_scan_sees_dedup_overlay_after_damage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let (small, big) = {
        let mut s = Store::create(&path).unwrap();
        let small = create(&mut s, "b-00001", 600, 3);
        let big = create(&mut s, "b-00002", 40_000, 7);
        s.compact(false).unwrap();
        (small, big)
    };
    let frames = framed_at(&path);
    let big_change = frames
        .iter()
        .find(|f| f.kind == kinds::CHANGE && f.hash == big)
        .copied()
        .unwrap();
    let small_change = frames
        .iter()
        .find(|f| f.kind == kinds::CHANGE && f.hash == small)
        .copied()
        .unwrap();
    // the big change's copy of its block is mapped, and its punched range reads as zeros: its
    // raw bytes no longer hash to the frame's hash
    let map = SpanMap::load(&path, MapOpen::ReadOnly).unwrap();
    assert!(map.is_target(&big_change.loc));
    drop(map);
    let seg = std::fs::read(seg_path(&path.join("segments"), big_change.loc.segment)).unwrap();
    let start = big_change.loc.offset as usize + HEADER;
    assert_ne!(
        Hash::of(&seg[start..start + big_change.len as usize]),
        big,
        "the mapped range is punched"
    );
    // one flipped byte in the small change's payload, and no index floor: the marker scan
    // alone decides
    let at = small_change.len / 2;
    let byte = seg[small_change.loc.offset as usize + HEADER + at as usize];
    poke(&path, &small_change, at, byte ^ 0x01);
    std::fs::remove_file(path.join("index.redb")).unwrap();
    let before = log_bytes(&path);
    let map_before = std::fs::read(path.join(SPANMAP_FILE)).unwrap();

    let e = Store::open(&path)
        .err()
        .expect("damage the mapped batch follows");
    assert_eq!(
        lengths(&log_bytes(&path)),
        lengths(&before),
        "no acknowledged byte is cut"
    );
    assert_eq!(log_bytes(&path), before, "no acknowledged byte is cut");
    assert_eq!(std::fs::read(path.join(SPANMAP_FILE)).unwrap(), map_before);
    assert!(torn_files(&path).is_empty(), "{:?}", torn_files(&path));
    let seg_file = seg_path(&path.join("segments"), small_change.loc.segment);
    let stop = small_change.loc.offset;
    let want = format!(
        "corruption at offset {stop} in {} damages acknowledged data; refusing to truncate. Frames before offset {stop} are intact: move the damaged segment aside or restore it from backup, then reopen",
        seg_file.display()
    );
    assert!(matches!(e, StoreError::Io(_)), "{e:?}");
    assert!(e.to_string().contains(&want), "{e}");
}

/// Three stores of the same history: one change mapped and committed, then three more changes.
/// Returns the path and the hashes of the three later changes.
fn mapped_then_three(path: &Path) -> Vec<Hash> {
    let mut s = Store::create(path).unwrap();
    create(&mut s, "b-00001", 40_000, 11);
    s.compact(false).unwrap();
    let ids = vec![
        create(&mut s, "b-00002", 40_000, 12),
        create(&mut s, "b-00003", 40_000, 13),
        create(&mut s, "b-00004", 40_000, 14),
    ];
    s.close().unwrap();
    ids
}

/// A compact whose longer append (three Map rows and a Through) fails at its sync, then a
/// shorter retry on the same handle (a map with room for two rows): the retry's journal ends
/// exactly at its own last row. The failed append's rows past it are cut, the committed rows
/// before it are kept, and the reopened map holds the committed rows and the retry's.
#[test]
fn r6208_failed_long_append_then_short_retry_cuts_only_failed_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    mapped_then_three(&path);
    let committed = std::fs::read(path.join(SPANMAP_FILE)).unwrap();
    let committed_map = SpanMap::load(&path, MapOpen::ReadOnly).unwrap();
    assert_eq!(committed_map.rows(), 2, "one Map row and its Through");
    let through = committed_map.through();

    let s = Store::open(&path).unwrap();
    let log = steps(Some("sync"));
    assert!(s.compact(false).is_err(), "the sync failure is an error");
    assert_eq!(*log.borrow(), ["scan", "append", "sync"]);
    clear_hooks();
    let failed = std::fs::read(path.join(SPANMAP_FILE)).unwrap();
    assert!(failed.starts_with(&committed));
    let r1 = committed.len();
    let r2 = r1 + row_len(&failed, r1);
    let r3 = r2 + row_len(&failed, r2);
    let r4 = r3 + row_len(&failed, r3);
    let r5 = r4 + row_len(&failed, r4);
    assert_eq!(r5, failed.len(), "three Map rows and a Through");

    // the retry has room for two rows only: two Map rows, and no Through
    dedup::cap_rows_for_tests(Some(5));
    let log = steps(None);
    s.compact(false).unwrap();
    clear_hooks();
    assert_published(&log.borrow());
    let journal = std::fs::read(path.join(SPANMAP_FILE)).unwrap();
    assert_eq!(
        journal.len(),
        r3,
        "the journal ends at the retry's last row"
    );
    assert_eq!(
        journal,
        failed[..r3],
        "the committed rows, then the retry's two rows; nothing of the failed append past them"
    );
    drop(s);

    let s = Store::open(&path).unwrap();
    assert!(s.open_report().quarantined.is_empty());
    drop(s);
    assert!(torn_files(&path).is_empty(), "{:?}", torn_files(&path));
    assert_eq!(std::fs::read(path.join(SPANMAP_FILE)).unwrap(), journal);
    let map = SpanMap::load(&path, MapOpen::ReadOnly).unwrap();
    assert_eq!(map.rows(), 4);
    assert_eq!(map.mappings().count(), 3);
    assert_eq!(map.through(), through, "the retry wrote no Through");
    assert_eq!(map.journal_len(), journal.len() as u64);
    assert!(!map.torn());
}

/// A compact whose journal cut fails: the error reaches the caller, nothing is published or
/// punched, and every payload reads as before. A later compact on the same handle maps the
/// same rows again, and its journal is the bytes a compact that never failed writes.
#[test]
fn r6208_set_len_failure_acknowledges_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let ids = mapped_then_three(&path);
    let reference = dir.path().join("reference");
    copy_dir(&path, &reference);
    let committed = std::fs::read(path.join(SPANMAP_FILE)).unwrap();
    let before = log_bytes(&path);

    let s = Store::open(&path).unwrap();
    let changes: Vec<Change> = ids.iter().map(|id| s.change(id).unwrap()).collect();
    let log = steps(None);
    dedup::fail_set_len_for_tests(true);
    let r = s.compact(false);
    clear_hooks();
    assert!(r.is_err(), "the failed cut is an error");
    assert_eq!(
        *log.borrow(),
        ["scan", "append"],
        "no sync, publish or punch"
    );
    assert_eq!(log_bytes(&path), before, "no mapped range is punched");
    for (id, c) in ids.iter().zip(&changes) {
        assert_eq!(&s.change(id).unwrap(), c);
    }
    let journal = std::fs::read(path.join(SPANMAP_FILE)).unwrap();
    assert!(journal.starts_with(&committed), "the committed rows stay");

    // the handle published nothing: the next compact maps the three changes again
    let log = steps(None);
    s.compact(false).unwrap();
    clear_hooks();
    assert_published(&log.borrow());
    drop(s);
    {
        let s = Store::open(&reference).unwrap();
        s.compact(false).unwrap();
    }
    assert_eq!(
        std::fs::read(path.join(SPANMAP_FILE)).unwrap(),
        std::fs::read(reference.join(SPANMAP_FILE)).unwrap(),
        "the journal a compact that never failed writes"
    );
    let map = SpanMap::load(&path, MapOpen::ReadOnly).unwrap();
    assert_eq!((map.rows(), map.mappings().count()), (6, 4));
    assert!(torn_files(&path).is_empty(), "{:?}", torn_files(&path));
}
