//! r59012 through the adapter: a hub prepares one pull of a snapshot's history and answers its
//! gets from it. A get reply is the batch's raw bytes, or those bytes as one zstd frame when the
//! caller accepts it; either way the checked bytes, keys, hashes and report counts are core's
//! `write_history_keys` of the same keys.

use crate::hub_world::{doc, land, project};
use rdy_adapter::stream::{
    BodyEncoding, KeyRow, ObjectKey, RowPage, StreamPurpose, StreamReader, check_batch,
};
use rdy_adapter::{Hash, StoreHandle};
use std::io::Read;
use std::path::Path;

const CANON: StreamPurpose = StreamPurpose::CanonHistory;
/// The zstd frame magic, little-endian.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const MAGIC: &[u8] = b"RDYSYNC\n";

/// A project of two landings; the second holds a long, repeating body that a frame shrinks.
fn world() -> (tempfile::TempDir, Hash) {
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let mut r = project(&pd);
    doc(&mut r, "w0", "Canon", "The hub keeps one canon.");
    land(&mut r, "w0");
    let body = "A clause that repeats itself, and then repeats itself again. ".repeat(400);
    doc(&mut r, "w1", "Extend", &body);
    let tip = land(&mut r, "w1");
    r.close().unwrap();
    (dir, tip)
}

fn read_all(mut file: std::fs::File) -> Vec<u8> {
    let mut out = Vec::new();
    file.read_to_end(&mut out).unwrap();
    out
}

fn all_keys(pull: &rdy_adapter::stream::PreparedPull) -> Vec<ObjectKey> {
    let mut out = Vec::new();
    let mut after = None;
    loop {
        let page = pull.page(after, 7).unwrap();
        out.extend(page.keys.iter().copied());
        after = page.next;
        if after.is_none() {
            return out;
        }
    }
}

/// The segment files of the project at `dir`.
fn segments(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out: Vec<_> = std::fs::read_dir(dir.join(".rdy").join("store").join("segments"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    out.sort();
    out
}

#[test]
fn r59012_adapter_get_encoding_keeps_raw_checks() {
    let (dir, tip) = world();
    let pd = dir.path().join("p");
    let h = StoreHandle::open(&pd).unwrap();
    let snap = h.snapshot().unwrap();
    let reply = snap.prepare_pull_reply(CANON, tip).unwrap();
    let pull = snap.prepare_pull(CANON, tip).unwrap();
    let whole = all_keys(&pull);
    assert!(whole.len() > 12);
    // the reply's pages are the pull's pages
    assert_eq!(reply.page(None, 1000).unwrap().keys, whole);

    let mut sets: Vec<Vec<ObjectKey>> = whole.chunks(5).map(<[_]>::to_vec).collect();
    sets.push(whole.clone());
    sets.push(vec![whole[1], whole[1], whole[0]]);
    let mut framed = 0;
    for keys in &sets {
        // core's own export of the same keys is the oracle
        let mut raw = Vec::new();
        let want = snap.write_history_keys(CANON, tip, keys, &mut raw).unwrap();

        // identity: the batch's own bytes, with no frame
        let plain = reply.write_keys_encoded(keys, false).unwrap();
        assert_eq!(plain.encoding, BodyEncoding::Identity);
        assert_eq!(plain.wire_bytes, raw.len() as u64);
        assert_eq!(plain.report, want);
        let body = read_all(plain.body);
        assert_eq!(body, raw);
        assert!(body.starts_with(MAGIC) && !body.starts_with(&ZSTD_MAGIC));

        // accepted: one frame when it is smaller, else the same bytes as identity
        let coded = reply.write_keys_encoded(keys, true).unwrap();
        assert_eq!(coded.report, want, "the report counts the raw batch");
        assert_eq!(coded.report.bytes + 85, raw.len() as u64);
        let body = read_all(coded.body);
        assert_eq!(body.len() as u64, coded.wire_bytes);
        let decoded = match coded.encoding {
            BodyEncoding::Zstd => {
                framed += 1;
                assert!(body.starts_with(&ZSTD_MAGIC));
                assert!(coded.wire_bytes < raw.len() as u64);
                zstd::stream::decode_all(&body[..]).unwrap()
            }
            BodyEncoding::Identity => {
                assert_eq!(coded.wire_bytes, raw.len() as u64);
                body
            }
        };
        assert_eq!(decoded, raw, "the same bytes, hashes and order");
        let checked = check_batch(&decoded[..], None).unwrap();
        assert_eq!(checked, want);
        assert_eq!(checked.digest, want.digest);
        // the prepared pull's own write is the same batch
        let mut again = Vec::new();
        assert_eq!(pull.write_keys(keys, &mut again).unwrap(), want);
        assert_eq!(again, raw);
    }
    assert!(framed > 0, "a repeating body travels as a frame");

    // a refusal produces no reply, whichever the encoding
    let outside = ObjectKey {
        kind: whole[0].kind,
        hash: Hash([9; 32]),
    };
    for accept in [false, true] {
        let e = reply.write_keys_encoded(&[outside], accept).unwrap_err();
        assert_eq!(e.code, "E_UNRESOLVED_REF");
    }

    // a source record that no longer reads is no reply either: the prose changes on disk after
    // the pull was prepared
    let mut changed = 0;
    for f in segments(&pd) {
        let mut bytes = std::fs::read(&f).unwrap();
        if let Some(at) = bytes
            .windows(24)
            .position(|w| w == &b"A clause that repeats it"[..])
        {
            bytes[at] ^= 1;
            std::fs::write(&f, &bytes).unwrap();
            changed += 1;
        }
    }
    assert!(changed > 0);
    for accept in [false, true] {
        let e = reply.write_keys_encoded(&whole, accept).unwrap_err();
        assert_eq!(e.code, "E_IO", "{e}");
    }
    drop(pull);
    drop(reply);
    drop(snap);
    h.close().unwrap();
}

/// The bytes of the frame that holds the object `hash` in the segment files of `dir`: a 4-byte
/// payload length, a kind byte, the hash and the payload.
fn stored_frame_len(dir: &Path, hash: &Hash) -> u64 {
    const HEADER: usize = 4 + 1 + 32;
    let mut found = Vec::new();
    for f in segments(dir) {
        let bytes = std::fs::read(&f).unwrap();
        for at in 5..bytes.len().saturating_sub(31) {
            if bytes[at..at + 32] != hash.0 {
                continue;
            }
            let len = u32::from_le_bytes(bytes[at - 5..at - 1].try_into().unwrap()) as usize;
            let body = bytes.get(at + 32..(at + 32).saturating_add(len));
            if body.is_some_and(|b| Hash::of(b) == *hash) {
                found.push((HEADER + len) as u64);
            }
        }
    }
    found.dedup();
    assert_eq!(found.len(), 1, "one frame length for {hash}: {found:?}");
    found[0]
}

#[test]
fn r6603_pull_page_gives_each_record_bytes() {
    let (dir, tip) = world();
    let pd = dir.path().join("p");
    let h = StoreHandle::open(&pd).unwrap();
    let snap = h.snapshot().unwrap();
    let first = snap
        .history_page(CANON, tip, None, None, 1000)
        .unwrap()
        .keys
        .into_iter()
        .find(|k| k.kind == rdy_store::kinds::LANDING && k.hash != tip)
        .expect("the first landing");
    for base in [None, Some(first.hash)] {
        let pull = snap.prepare_pull_with_base(CANON, tip, base).unwrap();
        let reply = snap.prepare_pull_reply_with_base(CANON, tip, base).unwrap();
        for limit in [1, 7, 1000] {
            let mut after = None;
            loop {
                // the rows are the page's keys, with the same cursor
                let page = pull.page(after, limit).unwrap();
                let rows: RowPage = pull.page_rows(after, limit).unwrap();
                assert_eq!(rows.next, page.next);
                assert_eq!(
                    rows.rows.iter().map(|r| r.key).collect::<Vec<_>>(),
                    page.keys
                );
                assert_eq!(reply.page_rows(after, limit).unwrap(), rows);
                for KeyRow { key, bytes } in &rows.rows {
                    assert_eq!(*bytes, stored_frame_len(&pd, &key.hash), "{key:?}");
                }
                after = page.next;
                if after.is_none() {
                    break;
                }
            }
        }
        // the bytes of a get's keys are the object frames of its batch
        let rows = pull.page_rows(None, 1000).unwrap().rows;
        let keys: Vec<ObjectKey> = rows.iter().map(|r| r.key).collect();
        let mut raw = Vec::new();
        pull.write_keys(&keys, &mut raw).unwrap();
        let (mut stream, _) = StreamReader::open_history(&raw[..]).unwrap();
        let mut sum = 0;
        while let Some(record) = stream.next().unwrap() {
            sum += 37 + record.frame_len();
        }
        assert_eq!(sum, rows.iter().map(|r| r.bytes).sum::<u64>());
    }
    // the refusals are the page's
    let pull = snap.prepare_pull(CANON, tip).unwrap();
    let outside = ObjectKey {
        kind: rdy_store::kinds::BLOCK,
        hash: Hash([9; 32]),
    };
    for (after, limit) in [(Some(outside), 10), (None, 0)] {
        let want = pull.page(after, limit).unwrap_err();
        let got = pull.page_rows(after, limit).unwrap_err();
        assert_eq!((got.code, got.message), (want.code, want.message));
    }
    drop(pull);
    drop(snap);
    h.close().unwrap();
}
