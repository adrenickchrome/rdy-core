//! hpb5 (D-D2NPN, D-48NYM; hub r-7GS51): a checked record source without a store. One sync batch
//! is checked whole by the take's own completeness checks, with nothing held, and then reads as
//! a record source: the take and the checked stream refuse the same malformed batches with the
//! same errors, and see the same facts of a valid one.
use rdy_model::signature::Signature;
use rdy_model::*;
use rdy_store::closure::{END_OF_LOG, StoreSource, closure, write_batch};
use rdy_store::kinds;
use rdy_store::object_refs::ObjectKey;
use rdy_store::stream_error::StreamError;
use rdy_store::stream_source::{CheckedStream, check_complete};
use rdy_store::sync_proof::ObjectSource;
use rdy_store::sync_stream::{StreamHeader, StreamReader, StreamRecord};
use rdy_store::take_batch::{TagChoice, TakeError, UploadFacts, UploadTarget};
use rdy_store::{Store, StoreReader};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Cursor, Seek, SeekFrom, Write};
use std::path::PathBuf;

fn key(kind: u8, hash: Hash) -> ObjectKey {
    ObjectKey { kind, hash }
}

fn prov(actor: &str, role: Role) -> Provenance {
    Provenance {
        actor: actor.into(),
        run: None,
        role,
        at_ms: 1,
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

fn change(view: &str, ops: Vec<Op>) -> Change {
    Change {
        view: view.into(),
        ops,
        deps: vec![],
        provenance: prov("agent:w", Role::Writer),
        justification: None,
        message: String::new(),
        links: ChangeLinks::default(),
        read_identity: None,
    }
}

fn answer(item: &str) -> Answer {
    Answer {
        item: item.into(),
        act: AnswerAct::Tag,
        option: None,
        label: None,
        options: vec![],
        card_hash: None,
        targets: vec![],
        person: prov("human:alice", Role::Approver),
        relayed_by: None,
        relay_evidence: None,
        evidence_kind: None,
        note: None,
    }
}

fn sig(subject: Hash, namespace: &str, n: u8) -> Signature {
    Signature {
        subject,
        namespace: namespace.into(),
        statement: format!("statement {n}").into_bytes(),
        sig: vec![n],
        signed_by: prov("human:alice", Role::Approver),
    }
}

/// A source project: one change of two blocks, landed, tagged `v1` with its relay answer, with
/// a signature of the landing and one of the tag.
struct Src {
    dir: tempfile::TempDir,
    path: PathBuf,
    repo: RepoId,
    landing: Hash,
    tag: Hash,
}

fn source() -> Src {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("src");
    let mut s = Store::create(&path).unwrap();
    s.commit_to_view(
        "work",
        change(
            "work",
            vec![
                Op::Create {
                    block: block("b-00001", "alpha"),
                },
                Op::Create {
                    block: block("b-00002", "beta"),
                },
            ],
        ),
    )
    .unwrap();
    let proposal = s
        .propose("work", "first", prov("agent:w", Role::Writer))
        .unwrap();
    let landing = s
        .land(&proposal, prov("human:alice", Role::Approver))
        .unwrap();
    let (tag, _relay) = s
        .put_tag_answered(
            &Tag {
                name: "v1".into(),
                landing,
                message: None,
                tagged_by: prov("human:alice", Role::Approver),
            },
            answer("tag:v1"),
        )
        .unwrap();
    s.put_signature(&sig(landing, "rdy-approval-v1", 1))
        .unwrap();
    s.put_signature(&sig(tag, "rdy-tag-v1", 2)).unwrap();
    let repo = s.repo_id().unwrap().unwrap();
    drop(s);
    Src {
        dir,
        path,
        repo,
        landing,
        tag,
    }
}

impl Src {
    fn reader(&self) -> (Store, StoreReader) {
        let s = Store::open(&self.path).unwrap();
        let r = s.reader();
        (s, r)
    }

    fn target(&self) -> UploadTarget {
        UploadTarget {
            tag: "v1".into(),
            landing: self.landing,
        }
    }

    /// Every record of the tag's closure, by key, and the closure's order.
    fn records(&self) -> (BTreeMap<ObjectKey, StreamRecord>, Vec<ObjectKey>) {
        let (_s, r) = self.reader();
        let c = closure(&r, self.tag, &BTreeSet::new()).unwrap();
        let mut source = StoreSource {
            reader: &r,
            end: END_OF_LOG,
        };
        let map = c
            .records
            .iter()
            .map(|k| (*k, source.record(*k).unwrap().unwrap()))
            .collect();
        (map, c.records)
    }

    /// The tag's closure as one batch less the keys of `known`, with its exact prerequisites.
    fn batch_without(&self, known: &BTreeSet<ObjectKey>) -> Vec<u8> {
        let (_s, r) = self.reader();
        let c = closure(&r, self.tag, known).unwrap();
        let header = StreamHeader::tag_history(
            rdy_store::format::baseline_features(),
            self.repo,
            self.tag,
            c.prerequisites,
        );
        let mut source = StoreSource {
            reader: &r,
            end: END_OF_LOG,
        };
        write_batch(&mut source, &header, &c.records, Vec::new())
            .unwrap()
            .0
    }

    fn batch(&self) -> Vec<u8> {
        self.batch_without(&BTreeSet::new())
    }

    /// `records` (in that order) as one batch rooted at the tag, with no prerequisites.
    fn batch_of(
        &self,
        records: &BTreeMap<ObjectKey, StreamRecord>,
        order: &[ObjectKey],
    ) -> Vec<u8> {
        let header = StreamHeader::tag_history(
            rdy_store::format::baseline_features(),
            self.repo,
            self.tag,
            vec![],
        );
        let mut source = records.clone();
        write_batch(&mut source, &header, order, Vec::new())
            .unwrap()
            .0
    }

    /// `bytes` as a file of the test directory, opened for reading.
    fn file(&self, name: &str, bytes: &[u8]) -> File {
        let p = self.dir.path().join(format!("{name}.rdysync"));
        std::fs::write(&p, bytes).unwrap();
        File::open(&p).unwrap()
    }
}

/// The take of `bytes` into a new holder: the facts its check saw, or its stream refusal.
fn take(src: &Src, name: &str, bytes: &[u8]) -> Result<UploadFacts, StreamError> {
    let path = src.dir.path().join(format!("holder-{name}"));
    let mut h = Store::create_holder(&path, src.repo).unwrap();
    let seen: RefCell<Option<UploadFacts>> = RefCell::new(None);
    let file = src.file(name, bytes);
    let got = h.take_batches(&[file], &src.target(), |_, facts| {
        *seen.borrow_mut() = Some(facts.clone());
        Ok::<_, StreamError>(TagChoice::Incoming)
    });
    match got {
        Ok(_) => Ok(seen.into_inner().expect("the check ran")),
        Err(TakeError::Stream(e)) => Err(e),
        Err(other) => panic!("{name}: not a stream refusal: {other:?}"),
    }
}

/// The checked stream of `bytes`: its facts, or its refusal.
fn open(bytes: &[u8]) -> Result<UploadFacts, StreamError> {
    CheckedStream::open(Cursor::new(bytes.to_vec())).map(|s| s.facts().clone())
}

/// Frames `frames` (kind and payload) under a header of `prerequisites`, rooted at `root`, as raw
/// bytes with a correct trailer, whatever the batch rules say of them.
fn raw(
    repo: &RepoId,
    root: Hash,
    prerequisites: &[ObjectKey],
    frames: &[(u8, Vec<u8>)],
) -> Vec<u8> {
    let mut out = b"RDYSYNC\n".to_vec();
    out.extend_from_slice(&2u32.to_le_bytes());
    let json = rdy_store::format::baseline_features().to_json();
    let mut header = (json.len() as u32).to_le_bytes().to_vec();
    header.extend_from_slice(&json);
    header.extend_from_slice(&repo.0);
    header.push(0);
    header.extend_from_slice(&root.0);
    header.extend_from_slice(&(prerequisites.len() as u32).to_le_bytes());
    for k in prerequisites {
        header.push(k.kind);
        header.extend_from_slice(&k.hash.0);
    }
    let mut chain = Vec::new();
    fn frame(out: &mut Vec<u8>, chain: Option<&mut Vec<u8>>, kind: u8, p: &[u8]) {
        let h = Hash::of(p);
        if let Some(chain) = chain {
            chain.push(kind);
            chain.extend_from_slice(&(p.len() as u64).to_le_bytes());
            chain.extend_from_slice(&h.0);
        }
        out.extend_from_slice(&(p.len() as u32).to_le_bytes());
        out.push(kind);
        out.extend_from_slice(&h.0);
        out.extend_from_slice(p);
    }
    frame(&mut out, Some(&mut chain), 0xF0, &header);
    for (kind, p) in frames {
        frame(&mut out, Some(&mut chain), *kind, p);
    }
    let mut trailer = (frames.len() as u64).to_le_bytes().to_vec();
    trailer.extend_from_slice(&(out.len() as u64).to_le_bytes());
    trailer.extend_from_slice(&Hash::of(&chain).0);
    frame(&mut out, None, 0xFF, &trailer);
    out
}

#[test]
fn hpb5_checked_stream_refuses_what_a_take_refuses() {
    let src = source();
    let (records, order) = src.records();
    // a valid batch: the same facts through both entry points
    let good = src.batch();
    let taken = take(&src, "good", &good).unwrap();
    let checked = open(&good).unwrap();
    assert_eq!(checked, taken);
    assert_eq!(checked.root_hash, src.tag);
    assert_eq!(checked.root.name, "v1");
    assert_eq!(
        checked.objects,
        order
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    );
    assert_eq!(checked.relay_answers.len(), 1);

    let block_key = *order.iter().find(|k| k.kind == kinds::BLOCK).unwrap();
    let landing_key = key(kinds::LANDING, src.landing);
    let mut corpus: Vec<(&str, Vec<u8>)> = vec![];
    // a missing dependency: a record the others need is only a prerequisite
    corpus.push((
        "missing block",
        src.batch_without(&BTreeSet::from([block_key])),
    ));
    corpus.push((
        "missing two",
        src.batch_without(&BTreeSet::from([block_key, landing_key])),
    ));
    // an unused record: an object no link or attachment reaches
    let mut orphaned = records.clone();
    let stray = StreamRecord::Present {
        encoding: 0,
        key: key(kinds::BLOB_CHUNK, Hash::of(b"stray chunk")),
        payload: b"stray chunk".to_vec(),
    };
    orphaned.insert(stray.key(), stray.clone());
    let mut with_stray = order.clone();
    with_stray.push(stray.key());
    corpus.push(("orphan", src.batch_of(&orphaned, &with_stray)));
    // a wrong hash: one payload byte flipped (the last record's, before the trailer)
    let mut flipped = good.clone();
    let at = flipped.len() - 86;
    flipped[at] ^= 1;
    corpus.push(("hash", flipped));
    // a bad trailer, a cut file and trailing bytes
    let mut cut = good.clone();
    cut.pop();
    corpus.push(("cut", cut));
    let mut trailing = good.clone();
    trailing.push(0);
    corpus.push(("trailing", trailing));
    let mut bad_trailer = good.clone();
    let n = bad_trailer.len();
    bad_trailer[n - 40] ^= 1;
    corpus.push(("trailer", bad_trailer));
    // a repeated key with other bytes cannot be framed by the writer; framed raw, it is refused
    let frames: Vec<(u8, Vec<u8>)> = order
        .iter()
        .map(|k| match &records[k] {
            StreamRecord::Present { payload, .. } => (k.kind, payload.clone()),
            other => panic!("a present record: {other:?}"),
        })
        .collect();
    let mut repeated = frames.clone();
    repeated.push(frames[0].clone());
    corpus.push(("repeated", raw(&src.repo, src.tag, &[], &repeated)));
    // an absent root that is no prerequisite
    let no_root: Vec<(u8, Vec<u8>)> = frames
        .iter()
        .filter(|(k, _)| *k != kinds::TAG && *k != kinds::ANSWER)
        .cloned()
        .collect();
    corpus.push(("no root", raw(&src.repo, src.tag, &[], &no_root)));
    for (name, bytes) in &corpus {
        let by_take = take(&src, name, bytes).unwrap_err();
        let by_stream = open(bytes).unwrap_err();
        assert_eq!(by_stream, by_take, "{name}");
    }
    // the refusals name what they say they do
    let missing = open(&corpus[0].1).unwrap_err();
    assert_eq!(
        (missing.code, missing.message.clone()),
        (
            "E_UNRESOLVED_REF",
            format!("stream prerequisite {block_key} is missing")
        )
    );
    // two missing: the first in key order
    let first = block_key.min(landing_key);
    let two = open(&corpus[1].1).unwrap_err();
    assert_eq!(
        two.message,
        format!("stream prerequisite {first} is missing")
    );
    let orphan = open(&corpus[2].1).unwrap_err();
    assert_eq!(
        (orphan.code, orphan.message.as_str(), orphan.object),
        (
            "E_BAD_RECORD",
            "stream record 0 at byte 0: object is outside the tag closure",
            Some(stray.key())
        )
    );
}

#[test]
fn hpb5_check_complete_reads_any_source() {
    let src = source();
    let (records, order) = src.records();
    let header = StreamHeader::tag_history(
        rdy_store::format::baseline_features(),
        src.repo,
        src.tag,
        vec![],
    );
    let mut map = records.clone();
    let facts = check_complete(&mut map, std::slice::from_ref(&header), &order).unwrap();
    assert_eq!(facts, open(&src.batch()).unwrap());
    // a record the source holds that is not incoming is never required to be reached
    let held = StreamRecord::Present {
        encoding: 0,
        key: key(kinds::BLOB_CHUNK, Hash::of(b"held chunk")),
        payload: b"held chunk".to_vec(),
    };
    map.insert(held.key(), held.clone());
    assert_eq!(
        check_complete(&mut map, std::slice::from_ref(&header), &order).unwrap(),
        facts
    );
    // incoming, it is outside the closure
    let mut incoming = order.clone();
    incoming.push(held.key());
    let e = check_complete(&mut map, std::slice::from_ref(&header), &incoming).unwrap_err();
    assert_eq!(
        e.message,
        "stream record 0 at byte 0: object is outside the tag closure"
    );
    assert_eq!(e.object, Some(held.key()));
    // a prerequisite the source holds is met; one it lacks is missing
    let block_key = *order.iter().find(|k| k.kind == kinds::BLOCK).unwrap();
    let with_pre = StreamHeader::tag_history(
        rdy_store::format::baseline_features(),
        src.repo,
        src.tag,
        vec![block_key],
    );
    let rest: Vec<ObjectKey> = order.iter().filter(|k| **k != block_key).copied().collect();
    let got = check_complete(&mut map, std::slice::from_ref(&with_pre), &rest).unwrap();
    assert_eq!(got.objects, {
        let mut v = rest.clone();
        v.sort();
        v
    });
    let mut lacking = records.clone();
    lacking.remove(&block_key);
    let e = check_complete(&mut lacking, std::slice::from_ref(&with_pre), &rest).unwrap_err();
    assert_eq!(
        e.message,
        format!("stream prerequisite {block_key} is missing")
    );
    // no header is no upload
    let e = check_complete(&mut map, &[], &order).unwrap_err();
    assert_eq!(e.message, "stream record 0 at byte 0: no batch files");
}

#[test]
fn hpb5_checked_stream_reads_each_record_again() {
    let src = source();
    let (records, order) = src.records();
    let bytes = src.batch();
    let mut stream = CheckedStream::open(Cursor::new(bytes.clone())).unwrap();
    for k in &order {
        assert!(stream.holds(k));
        assert_eq!(stream.read(*k).unwrap().as_ref(), Some(&records[k]), "{k}");
        assert_eq!(
            stream.record(*k).unwrap().as_ref(),
            Some(&records[k]),
            "{k}"
        );
        assert_eq!(stream.redaction_of(k), None);
    }
    let absent = key(kinds::BLOCK, Hash::of(b"absent"));
    assert!(!stream.holds(&absent));
    assert_eq!(stream.read(absent).unwrap(), None);
    // the tagged state: the landing's snapshot and its two blocks
    let (snapshot, blocks) = stream.materialize_tag().unwrap();
    assert_eq!(snapshot.blocks.len(), 2);
    let ids: Vec<&str> = blocks.keys().map(|b| b.as_str()).collect();
    assert_eq!(ids, ["b-00001", "b-00002"]);
    assert_eq!(blocks[&BlockId::parse("b-00001").unwrap()].body, "alpha");
    for (id, v) in &snapshot.blocks {
        assert_eq!(blocks[id].version_hash(), *v);
    }
    // input changed after the check is refused at the read, naming the record
    let path = src.dir.path().join("changed.rdysync");
    std::fs::write(&path, &bytes).unwrap();
    let stream = CheckedStream::open(File::open(&path).unwrap()).unwrap();
    let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    let at = bytes.len() as u64 - 86;
    f.seek(SeekFrom::Start(at)).unwrap();
    f.write_all(&[bytes[at as usize] ^ 1]).unwrap();
    drop(f);
    let last = {
        let (mut r, _) = StreamReader::open(Cursor::new(bytes.clone())).unwrap();
        let mut last = None;
        while let Some(rec) = r.next().unwrap() {
            last = Some(rec.key());
        }
        last.unwrap()
    };
    let e = stream.read(last).unwrap_err();
    assert!(
        e.message.ends_with("input changed during take"),
        "{}",
        e.message
    );
    assert_eq!(e.object, Some(last));
}

// ---------------------------------------------------------------------------------------------
// r6903: the record cache of one open

use rdy_store::closure::history_closure_before;
use rdy_store::stream_source::{
    OPEN_CACHE_BYTES, OPEN_CACHE_ENTRIES, OPEN_CACHE_ENTRY_BYTES, OpenCounts,
    open_cache_caps_for_tests, take_open_counts_for_tests, value_charge_for_tests,
};
use rdy_store::sync_stream::StreamPurpose;

/// The caps of the record cache: the default, none kept, and a few small ones.
const CAPS: [Option<(usize, usize)>; 4] = [
    None,
    Some((0, 0)),
    Some((1, 1 << 20)),
    Some((4096, OPEN_CACHE_ENTRY_BYTES)),
];

/// `f` under the cache caps `caps` (None: the default), with the open counts it made.
fn with_caps<T>(caps: Option<(usize, usize)>, f: impl FnOnce() -> T) -> (T, OpenCounts) {
    let _guard = caps.map(|(e, b)| open_cache_caps_for_tests(e, b));
    take_open_counts_for_tests();
    let out = f();
    (out, take_open_counts_for_tests())
}

/// A project of `n` landings on canon, each one creating a block and signed, as a canon
/// history rooted at its head: the store directory guard, the head and the stream.
fn canon_history(n: usize) -> (tempfile::TempDir, Hash, Vec<u8>) {
    canon_history_of(
        (0..n)
            .map(|i| block(&format!("b-{:05}", i + 1), &format!("body {i}")))
            .collect(),
    )
}

/// [`canon_history`] with one landing creating each of `blocks`.
fn canon_history_of(blocks: Vec<Block>) -> (tempfile::TempDir, Hash, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("src");
    let mut s = Store::create(&path).unwrap();
    let mut head = None;
    for (i, block) in blocks.into_iter().enumerate() {
        s.commit_to_view("work", change("work", vec![Op::Create { block }]))
            .unwrap();
        let p = s
            .propose("work", "next", prov("agent:w", Role::Writer))
            .unwrap();
        let l = s.land(&p, prov("human:alice", Role::Approver)).unwrap();
        s.put_signature(&sig(l, "rdy-approval-v1", i as u8))
            .unwrap();
        head = Some(l);
    }
    let head = head.expect("a landing");
    let r = s.reader();
    let found = history_closure_before(
        &r,
        StreamPurpose::CanonHistory,
        head,
        &BTreeSet::new(),
        None,
        END_OF_LOG,
    )
    .unwrap();
    let header = StreamHeader::canon_history(
        found.features,
        r.repo_id().unwrap().unwrap(),
        head,
        found.prerequisites,
    );
    let mut source = StoreSource {
        reader: &r,
        end: END_OF_LOG,
    };
    let bytes = write_batch(&mut source, &header, &found.records, Vec::new())
        .unwrap()
        .0;
    drop(r);
    drop(s);
    (dir, head, bytes)
}

/// The rooted open of `bytes` at `landing`: its facts, or its refusal.
fn rooted(bytes: &[u8], landing: Hash) -> Result<rdy_store::stream_source::RootedFacts, String> {
    match CheckedStream::open_rooted(Cursor::new(bytes.to_vec()), landing) {
        Ok(s) => Ok(s.facts().clone()),
        Err(rdy_store::stream_source::RootedError::Root(k)) => Err(format!("root {k}")),
        Err(rdy_store::stream_source::RootedError::Stream(e)) => Err(format!("{e:?}")),
    }
}

/// This thread's typed decodes so far: every bounded decode and every PLAN decode, each one
/// parse of record bytes into a value (the counters the open's own decode counts read).
fn decodes_now() -> u64 {
    rdy_store::bounded::decodes_for_tests() + rdy_store::plan_record::counts_for_tests().decodes
}

/// `f` under the cache caps `caps`, with its open counts and the typed decodes it made, as
/// measured around it.
fn with_caps_decodes<T>(
    caps: Option<(usize, usize)>,
    f: impl FnOnce() -> T,
) -> (T, OpenCounts, u64) {
    let before = decodes_now();
    let (out, n) = with_caps(caps, f);
    (out, n, decodes_now() - before)
}

/// A rooted open decodes each record the later checks need at most once: the batch check
/// decodes every record, the closure walk decodes each record it links once, and the value of a
/// kind the cache keeps answers the attachments, the deltas, the typed context (carried record
/// checks, plans, answers and their landings), the relay answers and step 7 with no decode.
/// Every request is the one the open makes with no cache (the same records asked for, in the
/// same order): each one is a frame read, a payload kept, or a value kept. Decodes and frame
/// reads are counted apart, and the decodes are also measured around the whole open. The cache
/// keeps at most its caps and nothing over them, and it is gone once the stream is opened: a
/// read after the checks goes to the input again.
#[test]
fn r6903_rooted_checks_share_only_bounded_decodes() {
    let (_dir, head, bytes) = canon_history(12);
    let (plain, none, none_total) = with_caps_decodes(Some((0, 0)), || rooted(&bytes, head));
    let facts = plain.unwrap();
    assert_eq!(
        (
            none.hits,
            none.decoded_hits,
            none.kept_entries,
            none.kept_bytes
        ),
        (0, 0, 0, 0)
    );
    let (cached, kept, kept_total) = with_caps_decodes(None, || rooted(&bytes, head));
    assert_eq!(cached.unwrap(), facts);
    eprintln!("r6903 open counts, no cache: {none:?}");
    eprintln!("r6903 open counts, cache:    {kept:?}");
    eprintln!("r6903 decodes around the open: {none_total} with no cache, {kept_total} with it");
    // the counts by check add up to every decode the open made
    assert_eq!(none.batch_decodes + none.check_decodes(), none_total);
    assert_eq!(kept.batch_decodes + kept.check_decodes(), kept_total);
    // the batch check decodes each record once either way
    assert_eq!(kept.batch_decodes, none.batch_decodes);
    assert_eq!(kept.batch_decodes, facts.objects.len() as u64);
    // with no cache the later checks decode records again; with it, the closure walk decodes
    // each record once and the deltas and the typed context decode nothing
    assert!(
        none.delta_decodes > 0 && none.context_decodes > 0,
        "{none:?}"
    );
    assert!(
        none.check_decodes() > facts.objects.len() as u64,
        "{none:?}"
    );
    assert!(kept.closure_decodes < none.closure_decodes, "{kept:?}");
    assert!(
        kept.check_decodes() <= facts.objects.len() as u64,
        "{kept:?}"
    );
    assert_eq!(kept.delta_decodes + kept.context_decodes, 0, "{kept:?}");
    assert!(kept_total < none_total, "{kept_total} vs {none_total}");
    // the same requests, some answered by a kept payload or a kept value
    assert_eq!(
        kept.open_reads() + kept.hits + kept.decoded_hits,
        none.open_reads()
    );
    assert!(kept.decoded_hits > 0, "{kept:?}");
    assert!(
        kept.open_reads() < none.open_reads(),
        "{kept:?} vs {none:?}"
    );
    // the checks before the closure walk read what they read before; the walk reads each
    // record once, and the checks after it read only what was not kept
    assert_eq!(
        (kept.prerequisite_reads, kept.root_reads),
        (none.prerequisite_reads, none.root_reads)
    );
    assert!(kept.closure_reads < none.closure_reads, "{kept:?}");
    assert_eq!(kept.delta_reads + kept.context_reads, 0, "{kept:?}");
    assert!(kept.kept_entries as usize <= OPEN_CACHE_ENTRIES);
    assert!(kept.kept_bytes as usize <= OPEN_CACHE_BYTES);

    // small caps keep within them; a record over the byte cap is never kept, nor its value
    let (small, n) = with_caps(Some((1, 1 << 20)), || rooted(&bytes, head));
    assert_eq!(small.unwrap(), facts);
    assert_eq!(n.kept_entries, 1, "{n:?}");
    assert_eq!(n.open_reads() + n.hits + n.decoded_hits, none.open_reads());
    let half = kept.kept_bytes as usize / 2;
    let (part, n) = with_caps(Some((4096, half)), || rooted(&bytes, head));
    assert_eq!(part.unwrap(), facts);
    assert!(n.kept_bytes as usize <= half, "{n:?}");
    assert!(n.kept_entries > 0, "{n:?}");
    assert_eq!(n.open_reads() + n.hits + n.decoded_hits, none.open_reads());
    let (tiny, n) = with_caps(Some((4096, OPEN_CACHE_ENTRY_BYTES)), || {
        rooted(&bytes, head)
    });
    assert_eq!(tiny.unwrap(), facts);
    assert_eq!(
        (n.hits, n.decoded_hits, n.kept_entries, n.kept_bytes),
        (0, 0, 0, 0),
        "{n:?}"
    );
    assert_eq!(n.check_decodes(), none.check_decodes(), "{n:?}");

    // the cache is the open's: a read of the opened stream goes to the input
    let stream = CheckedStream::open_rooted(Cursor::new(bytes.clone()), head).unwrap();
    take_open_counts_for_tests();
    let landing = key(kinds::LANDING, head);
    assert!(stream.read(landing).unwrap().is_some());
    let after = take_open_counts_for_tests();
    assert_eq!(
        (after.opened_reads, after.hits, after.decoded_hits),
        (1, 0, 0),
        "{after:?}"
    );
    // and another open of the same bytes starts with nothing kept
    let (_, again) = with_caps(None, || rooted(&bytes, head));
    assert_eq!(again, kept);

    // a tag stream: its root TAG, its relay answer's typed context and the relay check read
    // the kept values too
    let src = source();
    let batch = src.batch();
    let open = |b: &[u8]| CheckedStream::open(Cursor::new(b.to_vec())).map(|s| s.facts().clone());
    let (plain, none, none_total) = with_caps_decodes(Some((0, 0)), || open(&batch));
    let (cached, kept, kept_total) = with_caps_decodes(None, || open(&batch));
    eprintln!("r6903 tag open counts, no cache: {none:?}");
    eprintln!("r6903 tag open counts, cache:    {kept:?}");
    assert_eq!(cached.unwrap(), plain.unwrap());
    assert_eq!(none.batch_decodes + none.check_decodes(), none_total);
    assert_eq!(kept.batch_decodes + kept.check_decodes(), kept_total);
    assert!(
        none.context_decodes > 0 && none.relay_decodes > 0,
        "{none:?}"
    );
    assert_eq!(
        (kept.context_decodes, kept.relay_decodes, kept.delta_decodes),
        (0, 0, 0),
        "{kept:?}"
    );
    assert!(kept_total < none_total, "{kept_total} vs {none_total}");
    assert_eq!(
        kept.open_reads() + kept.hits + kept.decoded_hits,
        none.open_reads()
    );
}

/// A decoded value is kept only when what it holds fits the byte cap, whatever its record's
/// size. A change of 15,000 one-entry maps is a 75 KB record whose value holds about 10 MB (a
/// B-tree node per map; `map_cache_alloc` measures it by the allocator): its value is charged
/// over the cap and never kept, while its payload, which fits, is. The open's facts are the
/// ones it gives with no cache.
#[test]
fn r6903_a_value_over_the_byte_cap_is_never_kept() {
    let one = FieldValue::Map(BTreeMap::from([("k".to_string(), FieldValue::Null)]));
    let mut wide = block("b-00001", "wide");
    wide.fields = BTreeMap::from([("rows".to_string(), FieldValue::List(vec![one; 15_000]))]);
    let blocks = vec![wide, block("b-00002", "next"), block("b-00003", "last")];
    let (_dir, head, bytes) = canon_history_of(blocks);

    // the wide change's record and the charge of its decoded value
    let (mut r, _) = StreamReader::open(Cursor::new(bytes.clone())).unwrap();
    let mut wide_change = None;
    while let Some(rec) = r.next().unwrap() {
        if let StreamRecord::Present { payload, .. } = &rec
            && rec.key().kind == kinds::CHANGE
            && payload.len() > 50_000
        {
            let value = rdy_store::decoded_record::DecodedRecord::decode(&rec).unwrap();
            wide_change = Some((payload.len(), value_charge_for_tests(&value).unwrap()));
        }
    }
    let (payload, charge) = wide_change.expect("the wide change");
    eprintln!("r6903 wide change: payload {payload} B, value charged {charge} B");
    assert!(payload + OPEN_CACHE_ENTRY_BYTES < OPEN_CACHE_BYTES);
    assert!(charge > OPEN_CACHE_BYTES, "charged {charge}");

    let (plain, none) = with_caps(Some((0, 0)), || rooted(&bytes, head));
    let (cached, kept) = with_caps(None, || rooted(&bytes, head));
    eprintln!("r6903 wide open counts, cache: {kept:?}");
    assert_eq!(cached.unwrap(), plain.unwrap());
    assert_eq!(
        kept.open_reads() + kept.hits + kept.decoded_hits,
        none.open_reads()
    );
    // the closure walk decodes each record once and offers each value to the cache: the wide
    // change's payload is kept, its value never is, and the other values are
    assert_eq!(kept.closure_decodes, kept.batch_decodes, "{kept:?}");
    assert!(kept.kept_bytes as usize > payload, "{kept:?}");
    assert!((kept.kept_bytes as usize) < charge, "{kept:?}");
    assert!(kept.kept_bytes as usize <= OPEN_CACHE_BYTES, "{kept:?}");
    assert!(kept.decoded_hits > 0, "{kept:?}");
}

/// Streams with several faults at once are refused with the same first error whatever the
/// record cache keeps: the prerequisites, the root, the closure, the deltas, the typed
/// context, the applies and the drops are checked in their order, and a kept record answers
/// exactly what its frame would.
#[test]
fn r6903_rooted_error_precedence_is_unchanged() {
    let src = source();
    let (records, order) = src.records();
    let good = src.batch();
    let block_key = *order.iter().find(|k| k.kind == kinds::BLOCK).unwrap();
    let frames: Vec<(u8, Vec<u8>)> = order
        .iter()
        .map(|k| match &records[k] {
            StreamRecord::Present { payload, .. } => (k.kind, payload.clone()),
            other => panic!("a present record: {other:?}"),
        })
        .collect();
    let stray = (kinds::BLOB_CHUNK, b"stray chunk".to_vec());
    // the kinds a later check decodes again, garbled with a valid hash
    let garble = |kinds_: &[u8]| -> Vec<(u8, Vec<u8>)> {
        frames
            .iter()
            .map(|(k, p)| match kinds_.contains(k) {
                true => (*k, [p.as_slice(), b"\xff"].concat()),
                false => (*k, p.clone()),
            })
            .collect()
    };
    let mut corpus: Vec<(&str, Vec<u8>)> = vec![("good", good.clone())];
    // a missing prerequisite and an orphan: the prerequisite first
    let mut missing_and_orphan = frames.clone();
    missing_and_orphan.retain(|(k, _)| *k != kinds::BLOCK);
    missing_and_orphan.push(stray.clone());
    corpus.push((
        "prerequisite + orphan",
        raw(&src.repo, src.tag, &[block_key], &missing_and_orphan),
    ));
    // an orphan with garbled attachments: the closure walk's refusal or the decode's, whichever
    // comes first, by every cache
    let mut orphan_and_garbled = garble(&[kinds::ANSWER, kinds::SIGNATURE]);
    orphan_and_garbled.push(stray.clone());
    corpus.push((
        "orphan + garbled",
        raw(&src.repo, src.tag, &[], &orphan_and_garbled),
    ));
    corpus.push((
        "garbled answer + signature",
        raw(
            &src.repo,
            src.tag,
            &[],
            &garble(&[kinds::ANSWER, kinds::SIGNATURE]),
        ),
    ));
    corpus.push((
        "garbled signature",
        raw(&src.repo, src.tag, &[], &garble(&[kinds::SIGNATURE])),
    ));
    corpus.push((
        "garbled change + signature",
        raw(
            &src.repo,
            src.tag,
            &[],
            &garble(&[kinds::CHANGE, kinds::SIGNATURE]),
        ),
    ));
    corpus.push((
        "garbled landing + change",
        raw(
            &src.repo,
            src.tag,
            &[],
            &garble(&[kinds::LANDING, kinds::CHANGE]),
        ),
    ));
    let mut doubled = frames.clone();
    doubled.push(stray.clone());
    doubled.push((kinds::BLOB_CHUNK, b"another stray".to_vec()));
    corpus.push(("two orphans", raw(&src.repo, src.tag, &[], &doubled)));
    for (name, bytes) in &corpus {
        let results: Vec<_> = CAPS
            .iter()
            .map(|caps| with_caps(*caps, || open(bytes)).0)
            .collect();
        for r in &results[1..] {
            assert_eq!(r, &results[0], "{name}");
        }
        assert_eq!(
            results[0].is_ok(),
            *name == "good",
            "{name}: {:?}",
            results[0]
        );
    }

    // a canon history with its faults: a missing delta, a stray record, both
    let (_dir, head, bytes) = canon_history(6);
    let (header, recs) = {
        let (mut r, header) = StreamReader::open(Cursor::new(bytes.clone())).unwrap();
        let mut out = vec![];
        while let Some(rec) = r.next().unwrap() {
            out.push(rec);
        }
        (header, out)
    };
    let rebuild = |drop_kind: Option<u8>, extra: bool| -> Vec<u8> {
        let mut kept: Vec<StreamRecord> = recs.clone();
        if let Some(kind) = drop_kind
            && let Some(i) = kept.iter().position(|r| r.key().kind == kind)
        {
            kept.remove(i);
        }
        if extra {
            kept.push(StreamRecord::Present {
                key: key(kinds::BLOB_CHUNK, Hash::of(b"stray chunk")),
                encoding: 0,
                payload: b"stray chunk".to_vec(),
            });
        }
        let mut source: BTreeMap<ObjectKey, StreamRecord> =
            kept.iter().map(|r| (r.key(), r.clone())).collect();
        let order: Vec<ObjectKey> = kept.iter().map(StreamRecord::key).collect();
        write_batch(&mut source, &header, &order, Vec::new())
            .unwrap()
            .0
    };
    let canon: Vec<(&str, Vec<u8>)> = vec![
        ("canon good", bytes.clone()),
        ("canon orphan", rebuild(None, true)),
        (
            "canon no delta",
            rebuild(Some(kinds::SNAPSHOT_DELTA), false),
        ),
        (
            "canon no delta + orphan",
            rebuild(Some(kinds::SNAPSHOT_DELTA), true),
        ),
        (
            "canon no signature + orphan",
            rebuild(Some(kinds::SIGNATURE), true),
        ),
    ];
    let mut refused = 0;
    for (name, bytes) in &canon {
        let results: Vec<_> = CAPS
            .iter()
            .map(|caps| with_caps(*caps, || rooted(bytes, head)).0)
            .collect();
        for r in &results[1..] {
            assert_eq!(r, &results[0], "{name}");
        }
        refused += usize::from(results[0].is_err());
    }
    assert!(refused >= 2, "the faulted canon histories are refused");
}
