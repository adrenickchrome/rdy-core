//! r6702: object presence answered from the index. `history_facts::presence` reads each key's
//! place from the index and at most one frame by its location; the base log scan stays one
//! release as `presence_by_scan_for_tests`, the oracle these tests hold it to. The corpora: a
//! removal, an open batch at the captured end, frames written after the capture, and a key the
//! log held before the capture and writes again after it (with a hash two kinds share).
use crate::common;

use rdy_engine::follower::{self, FollowerCore};
use rdy_engine::history_facts::{self, MAX_KEYS, ObjectPresence};
use rdy_engine::redaction::RedactInput;
use rdy_engine::*;
use rdy_model::*;
use rdy_store::LandRequest;
use rdy_store::kinds;
use rdy_store::object_refs::ObjectKey;
use rdy_store::redaction::StoredFrame;
use rdy_store::segment::{Location, SegmentLog};
use rdy_store::sync_stream::{SYNC_KINDS, is_sync_kind};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const ORIGIN: Location = Location {
    segment: 0,
    offset: 0,
};

// ---------------------------------------------------------------------------------------------
// helpers

fn writer() -> Session {
    Session::human("human:founder".into(), Role::Writer).unwrap()
}

fn founder() -> Session {
    Session::human("human:founder".into(), Role::Approver).unwrap()
}

fn write(r: &mut Rdy, ops: Value) -> WriteResult {
    r.write(
        &writer(),
        WriteRequest {
            view: "work".into(),
            ops: serde_json::from_value(ops).unwrap(),
            justification: None,
            message: "write to work".into(),
        },
    )
    .unwrap()
}

/// Proposes view `work` under `title` and lands it. Returns the landing.
fn land(r: &mut Rdy, title: &str) -> Hash {
    let p = r
        .propose(&writer(), "work", title, Some(common::TEST_SUMMARY))
        .unwrap();
    common::confirm_exceptions(r, &founder(), &p);
    r.land(&founder(), &p.id).unwrap().parse().unwrap()
}

/// A project whose first landing holds a doc and `n` prose blocks. Returns the project and the
/// prose blocks' ids.
fn project(dir: &Path, n: usize) -> (Rdy, Vec<String>) {
    let mut r = Rdy::init(dir, "rdy-standard").unwrap();
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": "a", "title": "A", "doc_type": "page"}}),
    ];
    for i in 0..n {
        ops.push(json!({"op": "create", "type": "prose", "id": format!("$p{i}"), "parent": "$d", "body": format!("The launch code is ZEBRA-{i}.")}));
    }
    let w = write(&mut r, json!(ops));
    land(&mut r, "first");
    let ids = (0..n)
        .map(|i| w.created[&format!("$p{i}")].clone())
        .collect();
    (r, ids)
}

/// Removes every version of block `target` through the store's own landing path.
fn remove(r: &mut Rdy, target: String) {
    let req = r
        .redact(
            &writer(),
            RedactInput {
                targets: vec![target],
                reason_class: "secret".into(),
                reason: "a leaked code".into(),
                dry_run: false,
            },
        )
        .unwrap();
    assert!(req.redaction.is_some());
    let p = r
        .propose(&writer(), "work", "Remove the code", None)
        .unwrap();
    let version: Hash = p.id.parse().unwrap();
    r.seal_open().unwrap();
    r.store_mut().set_held(false).unwrap();
    r.store_mut()
        .land_atomic(LandRequest {
            proposal: version,
            accept: None,
            approver: Provenance {
                actor: "human:founder".into(),
                run: None,
                role: Role::Approver,
                at_ms: 1_000_000,
            },
            alt: None,
            relay: None,
            evidence: None,
            assessment: None,
        })
        .unwrap();
    r.store_mut().set_held(true).unwrap();
    r.invalidate();
}

fn key(kind: u8, hash: Hash) -> ObjectKey {
    ObjectKey { kind, hash }
}

/// Every portable key the log holds in `[origin, upto)` by its logical kind, removed frames
/// included, as the reader of `read` walks it.
fn stored_keys(read: &ReadState, upto: Location) -> BTreeSet<ObjectKey> {
    let mut out = BTreeSet::new();
    read.reader()
        .for_each_record_from(ORIGIN, upto, |_, frame, _| {
            let (kind, hash) = match frame {
                StoredFrame::Present { kind, hash, .. }
                | StoredFrame::Dropped { kind, hash, .. } => {
                    (rdy_store::codec::logical_kind(kind), hash)
                }
            };
            if is_sync_kind(kind) {
                out.insert(key(kind, hash));
            }
            Ok(())
        })
        .unwrap();
    out
}

/// The keys to ask: every stored key, every stored hash under every other portable kind, and
/// absent hashes under each portable kind.
fn probe_keys(stored: &BTreeSet<ObjectKey>) -> Vec<ObjectKey> {
    let mut out: BTreeSet<ObjectKey> = stored.clone();
    let hashes: BTreeSet<Hash> = stored.iter().map(|k| k.hash).collect();
    for h in hashes {
        for kind in SYNC_KINDS {
            out.insert(key(kind, h));
        }
    }
    for (i, kind) in SYNC_KINDS.into_iter().enumerate() {
        out.insert(key(kind, Hash([0xA0 ^ i as u8; 32])));
    }
    out.into_iter().collect()
}

/// Both answers to `keys` on `read`, required equal. Returns the rows.
fn same(read: &ReadState, keys: &[ObjectKey]) -> Vec<ObjectPresence> {
    let mut rows = vec![];
    for chunk in keys.chunks(MAX_KEYS) {
        let index = history_facts::presence(read, chunk).unwrap();
        let scan = history_facts::presence_by_scan_for_tests(read, chunk).unwrap();
        assert_eq!(index, scan, "the index and the scan disagree");
        rows.extend(index);
    }
    rows
}

/// The row of `k` in `rows`.
fn row(rows: &[ObjectPresence], k: ObjectKey) -> ObjectPresence {
    *rows.iter().find(|p| p.key == k).unwrap()
}

/// An error as its code, message and fix.
fn parts(e: RdyError) -> (String, String, String) {
    (e.code.to_string(), e.message, e.fix)
}

fn store_dir(root: &Path) -> PathBuf {
    root.join(".rdy").join("store")
}

/// Appends `frames` as one marked batch to the closed store under `root`, as a dump of an old
/// store can hold them.
fn append_raw(root: &Path, frames: &[(u8, Vec<u8>)]) {
    let (mut log, q) =
        SegmentLog::open_marked(&store_dir(root).join("segments"), 64 * 1024 * 1024, None).unwrap();
    assert!(q.is_empty());
    log.append_batch(frames).unwrap();
    log.sync().unwrap();
}

/// The raw kind and payload of the first frame of logical `kind` and hash `h` in `r`'s log.
fn raw_frame(r: &Rdy, kind: u8, h: Hash) -> (u8, Vec<u8>) {
    let mut out = None;
    r.store()
        .for_each_frame_from(ORIGIN, r.store().log_end(), |_, k, hash, payload, _| {
            if out.is_none() && hash == h && rdy_store::codec::logical_kind(k) == kind {
                out = Some((k, payload.to_vec()));
            }
            Ok(())
        })
        .unwrap();
    out.unwrap()
}

// ---------------------------------------------------------------------------------------------
// r6702

#[test]
fn r6702_index_presence_equals_the_scan() {
    let _clock = pin_clock(1_000_000);
    let base = tempfile::tempdir().unwrap();

    // a removal: the removed version and the change that embeds it are present and redacted
    {
        let dir = base.path().join("removal");
        let (mut r, ids) = project(&dir, 3);
        let before = r.read();
        let doomed = ids[1].clone();
        remove(&mut r, doomed);
        // the state captured before the removal is refused alike
        let keys = probe_keys(&stored_keys(&r.read(), r.read().seq()));
        assert_eq!(
            parts(history_facts::presence(&before, &keys[..10]).unwrap_err()),
            parts(history_facts::presence_by_scan_for_tests(&before, &keys[..10]).unwrap_err())
        );
        let read = r.read();
        let rows = same(&read, &keys);
        assert!(rows.iter().any(|p| p.present && p.redacted), "{rows:?}");
        assert!(rows.iter().any(|p| p.present && !p.redacted));
        assert!(rows.iter().any(|p| !p.present));
    }

    // an open batch at the captured end: its frames count for nothing in the captured state,
    // and for the state its seal publishes
    {
        let dir = base.path().join("open");
        let (mut r, _) = project(&dir, 2);
        let captured = r.read();
        let orphan = Block {
            id: BlockId::parse("d-00009").unwrap(),
            block_type: "doc".into(),
            parent: None,
            order: "a0".into(),
            fields: Default::default(),
            body: "nobody points here".into(),
            links: Default::default(),
            pins: Default::default(),
            foreign: Default::default(),
            read_identity: None,
        };
        let h = r.store_mut().put(kinds::BLOCK, &orphan).unwrap();
        assert!(r.store().open_batch().is_some(), "the batch is open");
        let o = key(kinds::BLOCK, h);
        let keys = probe_keys(&stored_keys(&captured, r.store().log_end()));
        assert!(keys.contains(&o));
        let rows = same(&captured, &keys);
        assert!(!row(&rows, o).present);
        r.seal_open().unwrap();
        let sealed = r.read();
        assert!(row(&same(&sealed, &keys), o).present);
        assert!(!row(&same(&captured, &keys), o).present);
    }

    // frames written after the capture are not in the captured state
    {
        let dir = base.path().join("after");
        let (mut r, ids) = project(&dir, 2);
        let captured = r.read();
        write(
            &mut r,
            json!([{"op": "update", "id": ids[0].clone(), "body": "a later version"}]),
        );
        let l2 = land(&mut r, "second");
        let now = r.read();
        let keys = probe_keys(&stored_keys(&now, now.seq()));
        let l2 = key(kinds::LANDING, l2);
        assert!(!row(&same(&captured, &keys), l2).present);
        assert!(row(&same(&now, &keys), l2).present);
    }

    // a key the log held before the capture, written again after it: the index's place of the
    // key is its later frame. The same bytes as a BLOB_CHUNK share the version's hash, so the
    // index's first frame of that hash is of another kind
    {
        let src = base.path().join("src");
        let (r, ids) = project(&src, 2);
        let v1 = r
            .read()
            .block(&Scope::Canon, &BlockId::parse(&ids[0]).unwrap())
            .unwrap()
            .version_hash();
        let (raw, bytes) = raw_frame(&r, kinds::BLOCK, v1);
        // a change's bytes under BLOB_CHUNK: a hash the log holds only as a change before
        let mut changes = vec![];
        r.store()
            .for_each_frame_from(ORIGIN, r.store().log_end(), |_, k, h, p, _| {
                if rdy_store::codec::logical_kind(k) == kinds::CHANGE {
                    changes.push((h, p.to_vec()));
                }
                Ok(())
            })
            .unwrap();
        let (change, change_bytes) = changes.pop().unwrap();
        r.close().unwrap();
        // before the capture: the version's bytes as a chunk too
        append_raw(&src, &[(kinds::BLOB_CHUNK, bytes.clone())]);
        let r = Rdy::open(&src).unwrap();
        let f0 = base.path().join("f0.rdydump");
        r.read().dump(&f0).unwrap();
        r.close().unwrap();
        // after the capture: the version and its chunk again, and the change's bytes as a chunk
        append_raw(
            &src,
            &[
                (raw, bytes.clone()),
                (kinds::BLOB_CHUNK, bytes.clone()),
                (kinds::BLOB_CHUNK, change_bytes),
            ],
        );
        let mut r = Rdy::open(&src).unwrap();
        write(
            &mut r,
            json!([{"op": "update", "id": ids[1].clone(), "body": "a later version"}]),
        );
        land(&mut r, "second");
        let f1 = base.path().join("f1.rdydump");
        r.read().dump_after_file(&f0, &f1).unwrap();
        r.close().unwrap();

        let fdir = base.path().join("follower");
        follower::seed(&f0, &fdir).unwrap();
        let mut core = FollowerCore::open(&fdir).unwrap();
        let captured = core.read().unwrap();
        core.follow(&f1).unwrap();
        let now = core.read().unwrap();
        let keys = probe_keys(&stored_keys(&now, now.seq()));
        let block = key(kinds::BLOCK, v1);
        let chunk = key(kinds::BLOB_CHUNK, v1);
        let change_chunk = key(kinds::BLOB_CHUNK, change);
        // the corpus holds what it claims: each key's index place is after the capture
        for k in [block, chunk, change_chunk] {
            assert!(keys.contains(&k), "{k}");
            let at = captured
                .reader()
                .kind_location(k.kind, &k.hash)
                .unwrap()
                .unwrap();
            assert!(at >= captured.seq(), "{k} at {at:?}");
        }
        let rows = same(&captured, &keys);
        assert!(row(&rows, block).present);
        assert!(row(&rows, chunk).present);
        assert!(!row(&rows, change_chunk).present);
        let rows = same(&now, &keys);
        assert!(row(&rows, change_chunk).present);
    }
}

#[test]
fn r6702_presence_reads_no_log_scan() {
    let _clock = pin_clock(1_000_000);
    for n in [10u32, 1_000] {
        let dir = tempfile::tempdir().unwrap();
        let (mut r, _) = project(dir.path(), 1);
        let mut prev = None;
        let mut landings = vec![];
        for i in 0..n {
            let h = r
                .store_mut()
                .put(kinds::LANDING, &landing_record(i, prev))
                .unwrap();
            landings.push(h);
            prev = Some(h);
        }
        r.seal_open().unwrap();
        let read = r.read();
        let stored = stored_keys(&read, read.seq());
        // a few keys, and every key
        let few = vec![
            key(kinds::LANDING, landings[0]),
            key(kinds::LANDING, landings[n as usize - 1]),
            key(kinds::BLOCK, landings[1]),
            key(kinds::BLOCK, Hash([7; 32])),
        ];
        let all = probe_keys(&stored);
        for keys in [&few[..], &all[..]] {
            let (rows, reads) = rdy_store::count_frame_reads_for_tests(|| {
                history_facts::presence(&read, keys).unwrap()
            });
            assert!(
                reads <= keys.len() as u64,
                "{n} landings: {reads} frame reads for {} keys",
                keys.len()
            );
            assert_eq!(
                rows,
                history_facts::presence_by_scan_for_tests(&read, keys).unwrap()
            );
        }
        // the counter counts: the scan reads every frame of the log
        let (_, scan) = rdy_store::count_frame_reads_for_tests(|| {
            history_facts::presence_by_scan_for_tests(&read, &few).unwrap()
        });
        assert!(scan > u64::from(n), "{n} landings: the scan read {scan}");
    }
}

#[test]
fn r6702_limits_and_errors_unchanged() {
    let _clock = pin_clock(1_000_000);
    let dir = tempfile::tempdir().unwrap();
    let (r, _) = project(dir.path(), 1);
    let read = r.read();
    // 100,001 keys
    let over: Vec<ObjectKey> = (0..=MAX_KEYS as u32)
        .map(|i| {
            let mut h = [0u8; 32];
            h[..4].copy_from_slice(&i.to_le_bytes());
            key(kinds::BLOCK, Hash(h))
        })
        .collect();
    assert_eq!(over.len(), 100_001);
    let want = (
        "E_LIMIT".to_string(),
        "object presence query exceeds 100000 keys".to_string(),
        "request at most 100000 object keys".to_string(),
    );
    assert_eq!(
        parts(history_facts::presence(&read, &over).unwrap_err()),
        want
    );
    assert_eq!(
        parts(history_facts::presence_by_scan_for_tests(&read, &over).unwrap_err()),
        want
    );
    // a non-portable kind
    for kind in [
        kinds::REF_UPDATE,
        kinds::BATCH_COMMIT,
        kinds::TRANSITION,
        0,
        200,
    ] {
        let keys = [key(kinds::BLOCK, Hash([1; 32])), key(kind, Hash([2; 32]))];
        let want = (
            "E_BAD_INPUT".to_string(),
            format!("object presence kind {kind} is not portable"),
            "request stored object kinds only".to_string(),
        );
        assert_eq!(
            parts(history_facts::presence(&read, &keys).unwrap_err()),
            want
        );
        assert_eq!(
            parts(history_facts::presence_by_scan_for_tests(&read, &keys).unwrap_err()),
            want
        );
    }
}

/// A landing record numbered `n` after `prev`, which nothing checks.
fn landing_record(n: u32, prev: Option<Hash>) -> LandingRecord {
    let mut proposal = [0u8; 32];
    proposal[..4].copy_from_slice(&n.to_le_bytes());
    LandingRecord {
        proposal: Hash(proposal),
        prev,
        state: Hash([2; 32]),
        approved_by: Provenance {
            actor: "human:founder".into(),
            run: None,
            role: Role::Approver,
            at_ms: 1,
        },
        changes: vec![],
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
