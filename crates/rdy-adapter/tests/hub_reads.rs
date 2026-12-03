//! The reads a hub needs to serve the sync steps, through the adapter alone: a page of a
//! history's keys after a given key, one batch of named keys, and the store's features. Core's
//! `write_history` is the oracle: a page's keys and a named-keys batch are exactly what it would
//! export for the same root and base. Stores are built through real writes and landings, with
//! tags (and their answers), a signature and a view, so the closures hold attachments.

use rdy_adapter::stream::{BatchReport, KeyPage, ObjectKey, StreamPurpose, check_batch};
use rdy_adapter::sync::{CanonMove, Moved};
use rdy_adapter::take::UploadTarget;
use rdy_adapter::{
    BriefRequest, FeatureClass, Hash, LinksRequest, LogRequest, OverviewRequest, QueryRequest,
    RdyError, ReadRequest, RepoId, Snapshot, StoreFeature, StoreFeatures, StoreHandle, TagsRequest,
    TraceRequest,
};
use rdy_engine::{Rdy, Session, SessionKind, WriteRequest, stream_export, tool_reads};
use rdy_model::foreign::{
    ForeignDerived, ForeignEntry, ForeignEvent, ForeignPublication, ForeignSource, ForeignVersion,
    selection_identity,
};
use rdy_model::{Block, BlockId, FieldValue, Provenance, Role};
use rdy_store::kinds;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};

/// The writer's clock of every move.
const AT: i64 = 1_763_164_800_000;

fn session(role: Role) -> Session {
    Session {
        actor: if role == Role::Approver {
            "human:founder".into()
        } else {
            "agent:a".into()
        },
        run: None,
        role,
        kind: SessionKind::Human,
    }
}

fn doc(r: &mut Rdy, view: &str, title: &str, body: &str) {
    r.write(
        &session(Role::Writer),
        WriteRequest {
            view: view.into(),
            ops: serde_json::from_value(json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"title": title, "doc_type": "page"}},
                {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}},
                {"op": "create", "type": "prose", "id": "$p", "parent": "$s", "body": body}
            ]))
            .unwrap(),
            justification: None,
            message: "scc8r".into(),
        },
    )
    .unwrap();
}

fn land(r: &mut Rdy, view: &str) -> Hash {
    let p = r
        .propose(&session(Role::Writer), view, view, Some("test summary"))
        .unwrap();
    r.land(&session(Role::Approver), &p.id)
        .unwrap()
        .parse()
        .unwrap()
}

fn tag(r: &mut Rdy, name: &str) -> Hash {
    r.tag(&session(Role::Approver), name, None, None).unwrap();
    r.store()
        .tags()
        .unwrap()
        .into_iter()
        .find(|(n, _, _)| n == name)
        .unwrap()
        .1
}

fn view_head_of(r: &Rdy, name: &str) -> Hash {
    r.store().reader().view_head(name).unwrap().unwrap().head
}

/// A project with two canon landings (each tagged; the first signed) and an open view `draft`
/// of two ops. Closed again.
struct World {
    dir: tempfile::TempDir,
    repo: RepoId,
    p1: Hash,
    p2: Hash,
    sig1: Hash,
    d_root: Hash,
    d_head: Hash,
}

impl World {
    fn path(&self) -> PathBuf {
        self.dir.path().join("p")
    }
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    std::fs::create_dir_all(&pd).unwrap();
    drop(Rdy::init(&pd, "rdy-standard").unwrap());
    let mut r = Rdy::open(&pd).unwrap();
    let repo = r.store().reader().repo_id().unwrap().unwrap();
    doc(&mut r, "w0", "Canon", "The hub keeps one canon.");
    let p1 = land(&mut r, "w0");
    tag(&mut r, "v1.0.0");
    let sig1 = r
        .store_mut()
        .put_signature(&rdy_adapter::history::Signature {
            subject: p1,
            namespace: "rdy-approval-v1".into(),
            statement: b"x".to_vec(),
            sig: b"not checked here".to_vec(),
            signed_by: Provenance {
                actor: "agent:s".into(),
                run: None,
                role: Role::Approver,
                at_ms: 7,
            },
        })
        .unwrap();
    r.seal_open().unwrap();
    doc(&mut r, "draft", "Draft", "Work in flight.");
    doc(&mut r, "draft", "Draft two", "More work in flight.");
    let d_head = view_head_of(&r, "draft");
    let mut d_root = d_head;
    while let Some(prev) = r.store().reader().view_op(&d_root).unwrap().prev {
        d_root = prev;
    }
    doc(&mut r, "w1", "Extend", "The canon moves forward.");
    let p2 = land(&mut r, "w1");
    tag(&mut r, "v2.0.0");
    r.close().unwrap();
    World {
        dir,
        repo,
        p1,
        p2,
        sig1,
        d_root,
        d_head,
    }
}

const CANON: StreamPurpose = StreamPurpose::CanonHistory;
const VIEW: StreamPurpose = StreamPurpose::ViewHistory;

fn key(kind: u8, hash: Hash) -> ObjectKey {
    ObjectKey { kind, hash }
}

/// What core's own `write_history` exports for the root and base: the oracle.
fn oracle(
    snap: &Snapshot,
    purpose: StreamPurpose,
    root: Hash,
    base: Option<Hash>,
) -> (Vec<u8>, BatchReport) {
    let mut out = Vec::new();
    let report = snap
        .write_history(purpose, root, base, &BTreeSet::new(), &mut out)
        .unwrap();
    (out, report)
}

/// Every page of `limit` keys, from the start, following each `next`.
fn pages(
    snap: &Snapshot,
    purpose: StreamPurpose,
    root: Hash,
    base: Option<Hash>,
    limit: usize,
) -> Vec<KeyPage> {
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let page = snap
            .history_page(purpose, root, base, after, limit)
            .unwrap();
        after = page.next;
        all.push(page);
        if after.is_none() {
            return all;
        }
    }
}

fn code(e: RdyError) -> String {
    e.code.to_string()
}

#[test]
fn scc8r_history_page_follows_write_history_order_after_a_key() {
    let w = world();
    let h = StoreHandle::open(&w.path()).unwrap();
    let snap = h.snapshot().unwrap();
    for (purpose, root, base) in [
        (CANON, w.p2, None),
        (CANON, w.p2, Some(w.p1)),
        (CANON, w.p1, None),
        (VIEW, w.d_head, None),
        (VIEW, w.d_head, Some(w.d_root)),
    ] {
        let (_, report) = oracle(&snap, purpose, root, base);
        assert!(report.keys.len() > 3, "the history is long enough to page");
        for limit in [1, 2, 100_000] {
            let ps = pages(&snap, purpose, root, base, limit);
            let joined: Vec<ObjectKey> = ps.iter().flat_map(|p| p.keys.clone()).collect();
            assert_eq!(
                joined, report.keys,
                "{purpose:?} {root} {base:?} limit {limit}"
            );
            let last = ps.len() - 1;
            for (i, p) in ps.iter().enumerate() {
                assert!(p.keys.len() <= limit && !p.keys.is_empty());
                if i == last {
                    assert_eq!(p.next, None, "the last page ends with a null next");
                } else {
                    assert_eq!(p.keys.len(), limit);
                    assert_eq!(p.next, p.keys.last().copied());
                }
            }
        }
        // `after` the last key is an empty page at the end
        let end = report.keys.last().copied();
        let page = snap.history_page(purpose, root, base, end, 5).unwrap();
        assert_eq!((page.keys.len(), page.next), (0, None));
        // `after` a middle key starts at the next key
        let mid = report.keys[1];
        let page = snap
            .history_page(purpose, root, base, Some(mid), 2)
            .unwrap();
        assert_eq!(page.keys, report.keys[2..4].to_vec());
    }
    drop(snap);
    h.close().unwrap();
}

#[test]
fn scc8r_history_page_base_the_store_lacks_counts_as_none() {
    let w = world();
    let h = StoreHandle::open(&w.path()).unwrap();
    let snap = h.snapshot().unwrap();
    let none = pages(&snap, CANON, w.p2, None, 100_000);
    let missing = Hash::of(b"a landing no store holds");
    assert_eq!(pages(&snap, CANON, w.p2, Some(missing), 100_000), none);
    // a held base removes its link closure but keeps later attachments of its records
    let held = pages(&snap, CANON, w.p2, Some(w.p1), 100_000);
    let (_, report) = oracle(&snap, CANON, w.p2, Some(w.p1));
    assert_eq!(held[0].keys, report.keys);
    let all = &none[0].keys;
    assert!(held[0].keys.len() < all.len());
    assert!(held[0].keys.iter().all(|k| all.contains(k)));
    assert!(!held[0].keys.contains(&key(kinds::LANDING, w.p1)));
    assert!(held[0].keys.contains(&key(kinds::LANDING, w.p2)));
    assert!(
        held[0].keys.contains(&key(kinds::SIGNATURE, w.sig1)),
        "a later signature of a base record still travels"
    );
    drop(snap);
    h.close().unwrap();
}

/// A holder that has taken nothing, and the batch files of `w`'s two canon pushes.
fn export_to(snap: &Snapshot, purpose: StreamPurpose, root: Hash, base: Option<Hash>, to: &Path) {
    let file = File::create(to).unwrap();
    snap.write_history(purpose, root, base, &BTreeSet::new(), file)
        .unwrap();
}

#[test]
fn scc8r_history_page_refusals_use_core_errors() {
    let w = world();
    let h = StoreHandle::open(&w.path()).unwrap();
    let snap = h.snapshot().unwrap();
    let unheld = Hash::of(b"no such root");
    let e = snap
        .history_page(CANON, unheld, None, None, 10)
        .unwrap_err();
    assert_eq!(code(e), "E_UNRESOLVED_REF");
    let e = snap
        .history_page(StreamPurpose::TagHistory, w.p2, None, None, 10)
        .unwrap_err();
    assert_eq!(code(e), "E_STREAM_PURPOSE");
    for limit in [0usize, 100_001] {
        let e = snap
            .history_page(CANON, w.p2, None, None, limit)
            .unwrap_err();
        assert_eq!(code(e), "E_LIMIT", "limit {limit}");
    }
    // an `after` outside the closure: a key the store lacks, and one it holds elsewhere
    let lacking = key(kinds::LANDING, unheld);
    let elsewhere = key(kinds::VIEW_OP, w.d_head);
    for after in [lacking, elsewhere] {
        let e = snap
            .history_page(CANON, w.p2, None, Some(after), 10)
            .unwrap_err();
        assert_eq!(code(e), "E_UNRESOLVED_REF", "{after:?}");
    }
    drop(snap);
    h.close().unwrap();

    // nothing is read past the snapshot's log end: a landing moved in after it is not there
    let hub = tempfile::tempdir().unwrap();
    let source = StoreHandle::open(&w.path()).unwrap();
    let s = source.snapshot().unwrap();
    let e1 = w.dir.path().join("e1.rdysync");
    let e2 = w.dir.path().join("e2.rdysync");
    export_to(&s, CANON, w.p1, None, &e1);
    export_to(&s, CANON, w.p2, Some(w.p1), &e2);
    drop(s);
    source.close().unwrap();
    let holder = StoreHandle::create_holder(hub.path(), w.repo).unwrap();
    let _clock = rdy_engine::pin_clock(AT);
    let c1 = holder.snapshot().unwrap();
    let q = c1.check_quarantine(&[File::open(&e1).unwrap()]).unwrap();
    holder.move_canon(&q, CanonMove::Seed, None).unwrap();
    let before = holder.snapshot().unwrap();
    let q = before
        .check_quarantine(&[File::open(&e2).unwrap()])
        .unwrap();
    assert_eq!(
        holder
            .move_canon(&q, CanonMove::Extend, Some(w.p1))
            .unwrap(),
        Moved::Moved { tip: w.p2 }
    );
    let after = holder.snapshot().unwrap();
    assert!(after.history_page(CANON, w.p2, None, None, 10).is_ok());
    let e = before
        .history_page(CANON, w.p2, None, None, 10)
        .unwrap_err();
    assert_eq!(code(e), "E_UNRESOLVED_REF");
    assert!(before.history_page(CANON, w.p1, None, None, 100).is_ok());
    drop((c1, q, before, after));
    holder.close().unwrap();
}

fn root_key(purpose: StreamPurpose, root: Hash) -> ObjectKey {
    match purpose {
        VIEW => key(kinds::VIEW_OP, root),
        _ => key(kinds::LANDING, root),
    }
}

#[test]
fn scc8r_named_keys_batch_has_its_purpose_root_and_only_those_records() {
    let w = world();
    let h = StoreHandle::open(&w.path()).unwrap();
    let snap = h.snapshot().unwrap();
    for (purpose, root) in [(CANON, w.p2), (VIEW, w.d_head)] {
        let (whole_bytes, whole) = oracle(&snap, purpose, root, None);
        let mut saw_root_prerequisite = false;
        for p in pages(&snap, purpose, root, None, 3) {
            let mut out = Vec::new();
            let report = snap
                .write_history_keys(purpose, root, &p.keys, &mut out)
                .unwrap();
            // the batch passes the check against the store's repo
            let checked = check_batch(out.as_slice(), Some(w.repo)).unwrap();
            assert_eq!(checked.keys, report.keys);
            assert_eq!(checked.header.purpose, purpose);
            assert_eq!(checked.header.tag, root);
            assert_eq!(report.header, checked.header);
            // exactly the named records, deltas (kind 30) included, in the order core writes
            // that set
            let named: BTreeSet<ObjectKey> = p.keys.iter().copied().collect();
            let written: BTreeSet<ObjectKey> = report.keys.iter().copied().collect();
            assert_eq!(written, named);
            let known: BTreeSet<ObjectKey> = whole
                .keys
                .iter()
                .copied()
                .filter(|k| !named.contains(k))
                .collect();
            let mut by_core = Vec::new();
            let core = snap
                .write_history(purpose, root, None, &known, &mut by_core)
                .unwrap();
            // core's export of the set cannot reach the delta of a landing it leaves out, so
            // it is the oracle for the other records, in order
            let without = |ks: &[ObjectKey]| -> Vec<ObjectKey> {
                ks.iter()
                    .copied()
                    .filter(|k| k.kind != kinds::SNAPSHOT_DELTA)
                    .collect()
            };
            assert_eq!(without(&report.keys), without(&core.keys));
            // every batch lists the features of the whole history, so batches of one get share
            // one header; core's export of the same set lists only what it needs
            assert_eq!(report.header.features, whole.header.features);
            // a delta of a landing the batch omits adds that landing (or its base delta) as a
            // prerequisite; check_batch has refused any prerequisite no record needs
            assert!(
                core.header
                    .prerequisites
                    .iter()
                    .all(|k| report.header.prerequisites.contains(k))
            );
            if !report.keys.iter().any(|k| k.kind == kinds::SNAPSHOT_DELTA) {
                assert_eq!(report.header.prerequisites, core.header.prerequisites);
            }
            // the root is a prerequisite exactly when it is not a record
            let rk = root_key(purpose, root);
            assert_eq!(
                report.header.prerequisites.contains(&rk),
                !report.keys.contains(&rk)
            );
            saw_root_prerequisite |= !report.keys.contains(&rk);
            // a record's missing needs are prerequisites, never records of the batch
            assert!(
                report
                    .header
                    .prerequisites
                    .iter()
                    .all(|k| !report.keys.contains(k))
            );
        }
        assert!(
            saw_root_prerequisite,
            "some page leaves the root to a later batch"
        );
        // all keys at once is the whole export, byte for byte
        let mut all = Vec::new();
        snap.write_history_keys(purpose, root, &whole.keys, &mut all)
            .unwrap();
        assert_eq!(all, whole_bytes);
        // input order and repeats do not matter
        let mut shuffled = whole.keys.clone();
        shuffled.reverse();
        shuffled.extend(whole.keys.iter().copied());
        let mut again = Vec::new();
        snap.write_history_keys(purpose, root, &shuffled, &mut again)
            .unwrap();
        assert_eq!(again, whole_bytes);
    }
    drop(snap);
    h.close().unwrap();
}

/// Writes `bytes` to a file in `dir`.
fn put(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

#[test]
fn scc8r_named_keys_split_landings_and_deltas_into_separate_batches() {
    let w = world();
    let source = StoreHandle::open(&w.path()).unwrap();
    let s = source.snapshot().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let (whole_bytes, whole) = oracle(&s, CANON, w.p2, None);
    let one = put(scratch.path(), "whole.rdysync", &whole_bytes);
    let is_delta = |k: &ObjectKey| k.kind == kinds::SNAPSHOT_DELTA;
    let deltas: Vec<ObjectKey> = whole.keys.iter().copied().filter(is_delta).collect();
    let rest: Vec<ObjectKey> = whole
        .keys
        .iter()
        .copied()
        .filter(|k| !is_delta(k))
        .collect();
    assert!(deltas.len() >= 2, "each landing has its delta");
    // a request of deltas alone gives exactly those records, with no landing
    let mut d_out = Vec::new();
    let d = s
        .write_history_keys(CANON, w.p2, &deltas, &mut d_out)
        .unwrap();
    assert_eq!(
        d.keys.iter().copied().collect::<BTreeSet<_>>(),
        deltas.iter().copied().collect()
    );
    assert!(d.keys.iter().all(is_delta));
    let checked = check_batch(d_out.as_slice(), Some(w.repo)).unwrap();
    assert_eq!(checked.keys, d.keys);
    // a request of landings and everything else but the deltas gives no delta
    let mut r_out = Vec::new();
    let r = s
        .write_history_keys(CANON, w.p2, &rest, &mut r_out)
        .unwrap();
    assert_eq!(
        r.keys.iter().copied().collect::<BTreeSet<_>>(),
        rest.iter().copied().collect()
    );
    assert!(r.keys.iter().any(|k| k.kind == kinds::LANDING));
    assert!(!r.keys.iter().any(is_delta));
    check_batch(r_out.as_slice(), Some(w.repo)).unwrap();
    // the two batches share one header shape (repo, purpose, root, features)
    assert_eq!(d.header.features, r.header.features);
    assert_eq!(d.header.tag, r.header.tag);
    // a single landing and a single delta, each alone
    let l0 = *rest.iter().find(|k| k.kind == kinds::LANDING).unwrap();
    let mut l_out = Vec::new();
    let l = s
        .write_history_keys(CANON, w.p2, &[l0], &mut l_out)
        .unwrap();
    assert_eq!(l.keys, vec![l0]);
    let mut x_out = Vec::new();
    let x = s
        .write_history_keys(CANON, w.p2, &[deltas[0]], &mut x_out)
        .unwrap();
    assert_eq!(x.keys, vec![deltas[0]]);
    check_batch(x_out.as_slice(), Some(w.repo)).unwrap();
    let d_file = put(scratch.path(), "deltas.rdysync", &d_out);
    let r_file = put(scratch.path(), "rest.rdysync", &r_out);
    drop(s);
    source.close().unwrap();

    // taken together (delta batch first, then the rest), they give what one export gives
    let _clock = rdy_engine::pin_clock(AT);
    let take = |name: &str, files: &[&PathBuf]| {
        let h = StoreHandle::create_holder(&scratch.path().join(name), w.repo).unwrap();
        let before = h.snapshot().unwrap();
        let handles: Vec<File> = files.iter().map(|p| File::open(p).unwrap()).collect();
        let q = before.check_quarantine(&handles).unwrap();
        let facts = q.facts().clone();
        assert_eq!(
            h.move_canon(&q, CanonMove::Seed, None).unwrap(),
            Moved::Moved { tip: w.p2 }
        );
        drop((before, q));
        h.close().unwrap();
        facts
    };
    let a = take("whole", &[&one]);
    let b = take("split", &[&d_file, &r_file]);
    assert_eq!(a.objects, b.objects);
    assert_eq!(a.min_rdy_after, b.min_rdy_after);
}

#[test]
fn scc8r_named_keys_batches_rebuild_the_whole_history() {
    let w = world();
    let source = StoreHandle::open(&w.path()).unwrap();
    let s = source.snapshot().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let (whole_bytes, whole) = oracle(&s, CANON, w.p2, None);
    let one = put(scratch.path(), "whole.rdysync", &whole_bytes);
    let mut paged = Vec::new();
    for (i, p) in pages(&s, CANON, w.p2, None, 3).iter().enumerate() {
        let mut out = Vec::new();
        s.write_history_keys(CANON, w.p2, &p.keys, &mut out)
            .unwrap();
        paged.push(put(scratch.path(), &format!("page{i}.rdysync"), &out));
    }
    assert!(paged.len() > 2);
    let source_pages = pages(&s, CANON, w.p2, None, 100_000);
    drop(s);
    source.close().unwrap();

    let _clock = rdy_engine::pin_clock(AT);
    let take = |name: &str, files: &[&PathBuf]| {
        let h = StoreHandle::create_holder(&scratch.path().join(name), w.repo).unwrap();
        let before = h.snapshot().unwrap();
        let handles: Vec<File> = files.iter().map(|p| File::open(p).unwrap()).collect();
        let q = before.check_quarantine(&handles).unwrap();
        let facts = q.facts().clone();
        assert_eq!(
            h.move_canon(&q, CanonMove::Seed, None).unwrap(),
            Moved::Moved { tip: w.p2 }
        );
        let after = h.snapshot().unwrap();
        let keys = pages(&after, CANON, w.p2, None, 100_000);
        let features = after.features().clone();
        let min = after.min_rdy();
        drop((before, q, after));
        h.close().unwrap();
        (facts, keys, features, min)
    };
    let a = take("whole", &[&one]);
    let refs: Vec<&PathBuf> = paged.iter().collect();
    let b = take("paged", &refs);
    // the same records (with their snapshot deltas), the same pages, features and minimum
    assert_eq!(a.0.objects, b.0.objects);
    assert!(
        a.0.objects.iter().any(|k| k.kind == kinds::SNAPSHOT_DELTA),
        "the deltas of kind 30 travel"
    );
    assert_eq!(a.0.min_rdy_after, b.0.min_rdy_after);
    assert_eq!(a.1, b.1);
    assert_eq!(a.1, source_pages);
    assert_eq!(a.1[0].keys, whole.keys);
    assert_eq!(a.2, b.2);
    assert_eq!(a.3, b.3);
}

#[test]
fn scc8r_named_keys_batch_refuses_keys_outside_the_closure() {
    let w = world();
    let h = StoreHandle::open(&w.path()).unwrap();
    let snap = h.snapshot().unwrap();
    // the store holds p2 and the draft view op, but p1's history does not
    let outside = [
        key(kinds::LANDING, w.p2),
        key(kinds::VIEW_OP, w.d_head),
        key(kinds::LANDING, Hash::of(b"the store lacks this")),
    ];
    let inside = snap.history_page(CANON, w.p1, None, None, 2).unwrap().keys;
    for bad in outside {
        let mut keys = inside.clone();
        keys.push(bad);
        let mut out = Vec::new();
        let e = snap
            .write_history_keys(CANON, w.p1, &keys, &mut out)
            .unwrap_err();
        assert_eq!(code(e), "E_UNRESOLVED_REF", "{bad:?}");
        assert!(out.is_empty(), "nothing is written for {bad:?}");
    }
    // root not held, and another purpose
    let mut out = Vec::new();
    let e = snap
        .write_history_keys(CANON, Hash::of(b"no root"), &inside, &mut out)
        .unwrap_err();
    assert_eq!(code(e), "E_UNRESOLVED_REF");
    let e = snap
        .write_history_keys(StreamPurpose::TagHistory, w.p1, &inside, &mut out)
        .unwrap_err();
    assert_eq!(code(e), "E_STREAM_PURPOSE");
    assert!(out.is_empty());
    // over the key limit: 100001 distinct keys; a repeated key counts once
    let many: Vec<ObjectKey> = (0..=100_000u32)
        .map(|i| key(kinds::LANDING, Hash::of(&i.to_be_bytes())))
        .collect();
    let e = snap
        .write_history_keys(CANON, w.p1, &many, &mut out)
        .unwrap_err();
    assert_eq!(code(e), "E_LIMIT");
    assert!(out.is_empty());
    let repeated = vec![inside[0]; 100_001];
    snap.write_history_keys(CANON, w.p1, &repeated, &mut out)
        .unwrap();
    assert!(!out.is_empty());
    check_batch(out.as_slice(), Some(w.repo)).unwrap();
    drop(snap);
    h.close().unwrap();
}

/// A consumer names the feature types from `rdy_adapter` alone.
fn _types_are_named(f: &StoreFeatures) -> Vec<(&str, FeatureClass)> {
    f.features
        .iter()
        .map(|x: &StoreFeature| (x.name.as_str(), x.class))
        .collect()
}

#[test]
fn scc8r_store_features_read_is_public() {
    let w = world();
    let _clock = rdy_engine::pin_clock(AT);
    // a project's snapshot gives the manifest as the store holds it
    let h = StoreHandle::open(&w.path()).unwrap();
    let snap = h.snapshot().unwrap();
    let names = _types_are_named(snap.features());
    assert!(!names.is_empty());
    drop(snap);
    h.close().unwrap();
    let raw = Rdy::open(&w.path()).unwrap();
    let manifest = raw.store().reader().store_features().unwrap();
    raw.close().unwrap();
    let h = StoreHandle::open(&w.path()).unwrap();
    assert_eq!(h.snapshot().unwrap().features(), &manifest);
    h.close().unwrap();

    // a feature activated after the snapshot is not in it: the first canon move of a holder
    // turns `hub_canon` on
    let scratch = tempfile::tempdir().unwrap();
    let source = StoreHandle::open(&w.path()).unwrap();
    let s = source.snapshot().unwrap();
    let e1 = scratch.path().join("e1.rdysync");
    export_to(&s, CANON, w.p1, None, &e1);
    drop(s);
    source.close().unwrap();
    let holder = StoreHandle::create_holder(&scratch.path().join("hub"), w.repo).unwrap();
    let before = holder.snapshot().unwrap();
    let has = |s: &Snapshot| s.features().features.iter().any(|f| f.name == "hub_canon");
    assert!(!has(&before));
    let q = before
        .check_quarantine(&[File::open(&e1).unwrap()])
        .unwrap();
    holder.move_canon(&q, CanonMove::Seed, None).unwrap();
    let after = holder.snapshot().unwrap();
    assert!(has(&after));
    assert!(!has(&before), "the earlier snapshot keeps what it captured");
    drop((before, q, after));
    holder.close().unwrap();
    let raw = Rdy::open_holder(&scratch.path().join("hub")).unwrap();
    let stored = raw.store().reader().store_features().unwrap();
    raw.close().unwrap();
    let holder = StoreHandle::open_holder(&scratch.path().join("hub")).unwrap();
    assert_eq!(holder.snapshot().unwrap().features(), &stored);
    holder.close().unwrap();
}

// ---------------------------------------------------------------------------------------------
// r6509: overview, query, tags and log as library reads

/// A holder that took two tags of a project with three landings: `v1.0.0` at the first, and
/// `v2.0.0` at the third. It has no canon.
struct Tagged {
    dir: tempfile::TempDir,
    landings: [Hash; 3],
    proposal: String,
}

impl Tagged {
    fn holder(&self) -> PathBuf {
        self.dir.path().join("holder")
    }
}

fn tagged_holder() -> Tagged {
    tagged_holder_with(|_, _| {})
}

/// [`tagged_holder`] with `extra` run on the project before the document of view `w<step>` is
/// written, so what it writes in that view lands with it.
fn tagged_holder_with(mut extra: impl FnMut(&mut Rdy, usize)) -> Tagged {
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    std::fs::create_dir_all(&pd).unwrap();
    drop(Rdy::init(&pd, "rdy-standard").unwrap());
    let mut r = Rdy::open(&pd).unwrap();
    let repo = r.store().reader().repo_id().unwrap().unwrap();
    extra(&mut r, 0);
    doc(&mut r, "w0", "First", "The first release.");
    let proposed = r
        .propose(&session(Role::Writer), "w0", "w0", Some("test summary"))
        .unwrap();
    let l1: Hash = r
        .land(&session(Role::Approver), &proposed.id)
        .unwrap()
        .parse()
        .unwrap();
    let t1 = tag(&mut r, "v1.0.0");
    let mut exports = vec![("v1.0.0", t1, l1)];
    extra(&mut r, 1);
    doc(&mut r, "w1", "Second", "Between the releases.");
    let l2 = land(&mut r, "w1");
    extra(&mut r, 2);
    doc(&mut r, "w2", "Third", "The second release.");
    let l3 = land(&mut r, "w2");
    let t2 = tag(&mut r, "v2.0.0");
    exports.push(("v2.0.0", t2, l3));
    let holder_dir = dir.path().join("holder");
    let mut holder = Rdy::create_holder(&holder_dir, repo).unwrap();
    for (name, tag_hash, landing) in exports {
        let mut out = Vec::new();
        stream_export::write(&r.read(), tag_hash, &BTreeSet::new(), &mut out).unwrap();
        let path = put(dir.path(), &format!("{name}.rdysync"), &out);
        rdy_engine::stream_take::take(
            &mut holder,
            &[File::open(&path).unwrap()],
            UploadTarget {
                tag: name.into(),
                landing,
            },
        )
        .unwrap();
    }
    holder.close().unwrap();
    r.close().unwrap();
    Tagged {
        dir,
        landings: [l1, l2, l3],
        proposal: proposed.r#ref,
    }
}

fn overview(scope: &str) -> OverviewRequest {
    OverviewRequest {
        scope: Some(scope.into()),
        ..Default::default()
    }
}

fn claims(scope: &str) -> QueryRequest {
    QueryRequest {
        filter: "type = prose".into(),
        scope: Some(scope.into()),
        ..Default::default()
    }
}

fn tags(scope: &str) -> TagsRequest {
    TagsRequest {
        scope: Some(scope.into()),
        ..Default::default()
    }
}

fn log(scope: &str) -> LogRequest {
    LogRequest {
        scope: Some(scope.into()),
        ..Default::default()
    }
}

fn landed_ids(rows: &Value) -> Vec<String> {
    rows.as_array()
        .unwrap_or_else(|| panic!("{rows:#}"))
        .iter()
        .map(|r| r["landing"].as_str().unwrap().to_string())
        .collect()
}

fn triple(e: RdyError) -> (&'static str, String, String) {
    (e.code, e.message, e.fix)
}

#[test]
fn r6509_holder_reads_at_tag_and_landing_scope() {
    let w = tagged_holder();
    let h = StoreHandle::open_holder(&w.holder()).unwrap();
    let snap = h.snapshot().unwrap();
    let [l1, l2, l3] = w.landings;
    // each scope with the landings its chain holds, newest first
    let scopes: [(String, Vec<Hash>); 6] = [
        ("tag:v1.0.0".into(), vec![l1]),
        ("tag:v2.0.0".into(), vec![l3, l2, l1]),
        (format!("landing:{l1}"), vec![l1]),
        (format!("landing:{l2}"), vec![l2, l1]),
        (format!("landing:{l3}"), vec![l3, l2, l1]),
        (format!("landing:{}", &l2.to_string()[..12]), vec![l2, l1]),
    ];
    for (scope, chain) in &scopes {
        let o = snap.overview(overview(scope)).unwrap();
        assert_eq!(o["tree"].as_array().unwrap().len(), chain.len(), "{o:#}");
        assert!(o["version_position"].is_object(), "{scope} {o:#}");
        // a library read has no session, no process and no transport member
        for absent in ["session", "open_report", "reminder", "next", "coverage"] {
            assert!(o.get(absent).is_none(), "{scope} {absent}: {o:#}");
        }
        let q = snap.query(claims(scope)).unwrap();
        assert_eq!(q["total"], json!(chain.len()), "{scope} {q:#}");
        // the tags are the snapshot's, whatever the scope
        let t = snap.read_tags(tags(scope)).unwrap();
        assert_eq!(t["current"], json!("v2.0.0"), "{scope} {t:#}");
        assert_eq!(t["versions"].as_array().unwrap().len(), 2, "{t:#}");
        let rows = snap.log(log(scope)).unwrap();
        let want: Vec<String> = chain.iter().map(Hash::to_string).collect();
        assert_eq!(landed_ids(&rows), want, "{scope}");
    }

    // a cut query carries no cursor
    let cut = snap
        .query(QueryRequest {
            max_tokens: Some(60),
            ..claims("tag:v2.0.0")
        })
        .unwrap();
    assert!(cut["matches"].as_array().unwrap().len() < 3, "{cut:#}");
    assert!(cut.get("next").is_none(), "{cut:#}");

    // log's rows are core's, and since, limit and landing read within the scope's chain
    let since = |scope: &str, since: String| {
        snap.log(LogRequest {
            since: Some(since),
            ..log(scope)
        })
    };
    let rows = since("tag:v2.0.0", "tag:v1.0.0".into()).unwrap();
    assert_eq!(landed_ids(&rows), [l3.to_string(), l2.to_string()]);
    assert_eq!(rows[0]["tags"], json!(["v2.0.0"]));
    let rows = since(&format!("landing:{l2}"), format!("landing:{l1}")).unwrap();
    assert_eq!(landed_ids(&rows), [l2.to_string()]);
    for outside in ["tag:v2.0.0".to_string(), format!("landing:{l3}")] {
        let e = since("tag:v1.0.0", outside.clone()).unwrap_err();
        assert_eq!(e.code, "E_NOT_FOUND", "{outside} {e:#?}");
    }
    let rows = snap
        .log(LogRequest {
            limit: Some(2),
            ..log("tag:v2.0.0")
        })
        .unwrap();
    assert_eq!(landed_ids(&rows), [l3.to_string(), l2.to_string()]);
    let one = |scope: &str, landing: Hash, max_tokens| {
        snap.log(LogRequest {
            landing: Some(landing.to_string()),
            max_tokens,
            ..log(scope)
        })
    };
    let shown = one("tag:v2.0.0", l2, None).unwrap();
    assert_eq!(shown["landing"]["landing"], json!(l2.to_string()));
    assert!(shown["diff"]["entries"].is_array(), "{shown:#}");
    let cut = one("tag:v2.0.0", l2, Some(400)).unwrap();
    assert_eq!(cut["diff"]["truncated"], json!(true), "{cut:#}");
    assert!(cut["diff"].get("next").is_none(), "{cut:#}");
    let e = one("tag:v1.0.0", l3, None).unwrap_err();
    assert_eq!(e.code, "E_NOT_FOUND", "{e:#?}");
    // a tag off the chain names no landing of it either
    let e = snap
        .log(LogRequest {
            landing: Some("tag:v2.0.0".into()),
            ..log("tag:v1.0.0")
        })
        .unwrap_err();
    assert_eq!(e.code, "E_NOT_FOUND", "{e:#?}");

    // a view scope, a proposal scope and page are refused as read refuses them
    let read = |scope: Option<&str>, page: Option<&str>| {
        triple(
            snap.read(ReadRequest {
                id: "x".into(),
                scope: scope.map(String::from),
                page: page.map(String::from),
                ..Default::default()
            })
            .unwrap_err(),
        )
    };
    let proposal = format!("proposal:{}", w.proposal);
    for scope in ["work", "view:work", "inflight", proposal.as_str()] {
        let refused = [
            snap.overview(overview(scope)).map(drop),
            snap.query(claims(scope)).map(drop),
            snap.read_tags(tags(scope)).map(drop),
            snap.log(log(scope)).map(drop),
        ];
        for got in refused {
            let e = got.unwrap_err();
            assert_eq!(e.code, "E_BAD_INPUT", "{scope} {e:#?}");
            // a view's refusal says what read's says; the fix leaves proposals out
            if scope != proposal {
                assert_eq!(e.message, read(Some(scope), None).1, "{scope}");
            }
        }
    }
    // a holder has no canon, named or by default
    for scope in [Some("canon"), None] {
        let want = read(scope, None);
        assert_eq!(want.0, "E_BAD_INPUT");
        let scope = scope.map(String::from);
        let refused = [
            snap.overview(OverviewRequest {
                scope: scope.clone(),
                ..Default::default()
            })
            .map(drop),
            snap.query(QueryRequest {
                scope: scope.clone(),
                ..claims("canon")
            })
            .map(drop),
            snap.read_tags(TagsRequest {
                scope: scope.clone(),
                ..Default::default()
            })
            .map(drop),
            snap.log(LogRequest {
                scope: scope.clone(),
                ..Default::default()
            })
            .map(drop),
        ];
        for got in refused {
            assert_eq!(triple(got.unwrap_err()), want, "{scope:?}");
        }
    }
    let cursor = format!("{}:1", "ab".repeat(32));
    let want = read(Some("tag:v1.0.0"), Some(&cursor));
    let page = Some(cursor.clone());
    let refused = [
        snap.overview(OverviewRequest {
            page: page.clone(),
            ..overview("tag:v1.0.0")
        })
        .map(drop),
        snap.query(QueryRequest {
            page: page.clone(),
            ..claims("tag:v1.0.0")
        })
        .map(drop),
        snap.read_tags(TagsRequest {
            page: page.clone(),
            ..tags("tag:v1.0.0")
        })
        .map(drop),
        snap.log(LogRequest {
            page: page.clone(),
            ..log("tag:v1.0.0")
        })
        .map(drop),
    ];
    for got in refused {
        assert_eq!(triple(got.unwrap_err()), want);
    }
    let e = snap
        .log(LogRequest {
            verify: Some(true),
            ..log("tag:v1.0.0")
        })
        .unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e:#?}");
    assert!(
        snap.log(LogRequest {
            verify: Some(false),
            ..log("tag:v1.0.0")
        })
        .is_ok()
    );
    // a request refuses a key it does not know
    assert!(serde_json::from_value::<OverviewRequest>(json!({"brief": true})).is_err());
    assert!(serde_json::from_value::<QueryRequest>(json!({"filter": "x", "brief": true})).is_err());
    assert!(serde_json::from_value::<TagsRequest>(json!({"brief": true})).is_err());
    assert!(serde_json::from_value::<LogRequest>(json!({"brief": true})).is_err());
    drop(snap);
    h.close().unwrap();
}

/// A store with a canon, a project or a holder seeded with one, reads it: each entry gives the
/// engine builder's reply on the same state.
#[test]
fn r6509_canon_reads_equal_the_builders() {
    let w = world();
    let hub = tempfile::tempdir().unwrap();
    let source = StoreHandle::open(&w.path()).unwrap();
    let s = source.snapshot().unwrap();
    let e2 = w.dir.path().join("e2.rdysync");
    export_to(&s, CANON, w.p2, None, &e2);
    drop(s);
    source.close().unwrap();
    let holder = StoreHandle::create_holder(&hub.path().join("h"), w.repo).unwrap();
    let before = holder.snapshot().unwrap();
    let q = before
        .check_quarantine(&[File::open(&e2).unwrap()])
        .unwrap();
    holder.move_canon(&q, CanonMove::Seed, None).unwrap();
    drop((before, q));
    holder.close().unwrap();

    for root in [w.path(), hub.path().join("h")] {
        let r = if root == w.path() {
            Rdy::open(&root).unwrap()
        } else {
            Rdy::open_holder(&root).unwrap()
        };
        let state = r.read();
        let rows = tool_reads::log_reply(&state, &None, &Default::default())
            .unwrap()
            .reply;
        let tags_want = tool_reads::tags_reply(&state, &None).unwrap();
        let query_want = tool_reads::query_reply(
            &state,
            "canon",
            &None,
            &tool_reads::QueryInput {
                filter: "type = prose",
                page: None,
                max_tokens: None,
            },
        )
        .unwrap()
        .reply;
        let overview_want =
            tool_reads::overview_reply(&state, "canon", &None, None, &Default::default()).unwrap();
        drop(state);
        r.close().unwrap();
        let h = if root == w.path() {
            StoreHandle::open(&root).unwrap()
        } else {
            StoreHandle::open_holder(&root).unwrap()
        };
        let snap = h.snapshot().unwrap();
        assert_eq!(landed_ids(&rows), [w.p2.to_string(), w.p1.to_string()]);
        assert_eq!(snap.log(LogRequest::default()).unwrap(), rows);
        assert_eq!(snap.read_tags(TagsRequest::default()).unwrap(), tags_want);
        let q = snap
            .query(QueryRequest {
                filter: "type = prose".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(q, query_want);
        assert_eq!(
            snap.overview(OverviewRequest::default()).unwrap(),
            overview_want
        );
        drop(snap);
        h.close().unwrap();
    }
}

/// The holder at `root` as its store reads it once closed: the log end, a digest of every index
/// table, and every ref.
fn holder_state(root: &Path) -> (String, Hash, Vec<(String, Vec<u8>)>) {
    let r = Rdy::open_holder(root).unwrap();
    let reader = r.store().reader();
    let tables = reader.index_tables_for_tests().unwrap();
    let digest = Hash::of(format!("{tables:?}").as_bytes());
    let refs = reader.refs_with_prefix("").unwrap();
    let end = format!("{:?}", r.store().log_end());
    drop(reader);
    r.close().unwrap();
    (end, digest, refs)
}

#[test]
fn r6509_library_reads_write_nothing() {
    let w = tagged_holder();
    let before = holder_state(&w.holder());
    assert!(!before.2.is_empty());
    let h = StoreHandle::open_holder(&w.holder()).unwrap();
    let snap = h.snapshot().unwrap();
    let [l1, l2, _] = w.landings;
    for scope in ["tag:v1.0.0".to_string(), format!("landing:{l2}")] {
        snap.overview(overview(&scope)).unwrap();
        snap.query(claims(&scope)).unwrap();
        snap.read_tags(tags(&scope)).unwrap();
        snap.log(log(&scope)).unwrap();
        snap.log(LogRequest {
            landing: Some(l1.to_string()),
            ..log(&scope)
        })
        .unwrap();
    }
    snap.log(log("canon")).unwrap_err();
    drop(snap);
    h.close().unwrap();
    assert_eq!(holder_state(&w.holder()), before);
}

/// The repo that the cited fixture's link `core` reads.
const CITED: RepoId = RepoId([7; 16]);

fn ops(r: &mut Rdy, view: &str, ops: Value) -> Value {
    let written = r
        .write(
            &session(Role::Writer),
            WriteRequest {
                view: view.into(),
                ops: serde_json::from_value(ops).unwrap(),
                justification: None,
                message: "r65011".into(),
            },
        )
        .unwrap();
    serde_json::to_value(written).unwrap()["created"].clone()
}

/// Delivers one accepted decision to the link `link`, written straight to the store.
fn deliver(r: &mut Rdy, link: &str) {
    let block = Block {
        id: BlockId::parse("d-FRGNX").unwrap(),
        block_type: "decision".into(),
        parent: None,
        order: "V".into(),
        fields: [("statement", "Use X."), ("status", "accepted")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), FieldValue::Str(v.into())))
            .collect(),
        body: String::new(),
        links: Default::default(),
        pins: Default::default(),
        foreign: Default::default(),
        read_identity: None,
    };
    let version = block.version_hash();
    let selection = std::collections::BTreeMap::from([(block.id.clone(), version)]);
    let entry = ForeignEntry {
        repo: CITED,
        source: ForeignSource::Link {
            link: link.into(),
            site: "hub.example".into(),
            at_ms: AT,
        },
        event: ForeignEvent::Delivery {
            prev: None,
            publication: ForeignPublication {
                tag: "v1".into(),
                profile: "pf-AGNT1".into(),
                profile_version: None,
            },
            set: None,
            added: vec![ForeignVersion {
                id: block.id.clone(),
                version,
                content: Hash::of(b"the cited content"),
                encoding: 0,
                derived: ForeignDerived::default(),
            }],
            changed: vec![],
            removed: vec![],
            shells: vec![],
            selection: selection_identity(selection.iter()).unwrap(),
        },
    };
    r.store_mut()
        .put_foreign(&entry, std::slice::from_ref(&block))
        .unwrap();
    r.publish_after_foreign_for_tests().unwrap();
}

/// [`tagged_holder`] with a decision and a claim it decides at `v1.0.0`, a repo link at the
/// second landing, and a claim that cites the link's delivery at `v2.0.0`.
struct Cited {
    w: Tagged,
    claim: String,
    decision: String,
    citing: String,
}

fn cited_holder() -> Cited {
    let mut made = Value::Null;
    let (mut link, mut citing) = (String::new(), String::new());
    let w = tagged_holder_with(|r, step| match step {
        0 => {
            made = ops(
                r,
                "w0",
                json!([
                    {"op": "create", "type": "doc", "id": "$doc", "fields": {"title": "Guide", "doc_type": "page"}},
                    {"op": "create", "type": "section", "id": "$s", "parent": "$doc", "fields": {"title": "Rules"}},
                    {"op": "create", "type": "decision", "id": "$d", "parent": "$s",
                     "fields": {"statement": "Keep a ledger.", "status": "proposed"}},
                    {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "The ledger is kept.",
                     "links": {"decided_by": ["$d"]}}
                ]),
            );
        }
        1 => {
            let created = ops(
                r,
                "w1",
                json!([{"op": "create", "type": "repo_link", "id": "$core", "parent": made["$doc"],
                        "fields": {"alias": "core", "repo": CITED.to_string(), "profile": "pf-AGNT1"}}]),
            );
            link = created["$core"].as_str().unwrap().to_string();
        }
        _ => {
            deliver(r, &link);
            let created = ops(
                r,
                "w2",
                json!([{"op": "create", "type": "claim", "id": "$f", "parent": made["$s"],
                        "body": "Follow {{core:d-FRGNX}}."}]),
            );
            citing = created["$f"].as_str().unwrap().to_string();
        }
    });
    let id = |name: &str| made[name].as_str().unwrap().to_string();
    Cited {
        claim: id("$c"),
        decision: id("$d"),
        citing,
        w,
    }
}

fn links(scope: &str) -> LinksRequest {
    LinksRequest {
        scope: Some(scope.into()),
        ..Default::default()
    }
}

fn trace(id: &str, scope: &str) -> TraceRequest {
    TraceRequest {
        id: id.into(),
        scope: Some(scope.into()),
        ..Default::default()
    }
}

fn brief(id: &str, scope: &str) -> BriefRequest {
    BriefRequest {
        ids: Some(vec![id.into()]),
        scope: Some(scope.into()),
        ..Default::default()
    }
}

/// A library briefing carries no token and no cursor.
fn assert_tokenless(b: &Value) {
    assert!(b["base"]["blocks"].is_array(), "{b:#}");
    assert!(b["base"].get("token").is_none(), "{b:#}");
    for absent in ["next", "reminder"] {
        assert!(b.get(absent).is_none(), "{absent}: {b:#}");
    }
}

#[test]
fn r65011_holder_reads_at_tag_and_landing_scope() {
    let c = cited_holder();
    let h = StoreHandle::open_holder(&c.w.holder()).unwrap();
    let snap = h.snapshot().unwrap();
    let [l1, l2, l3] = c.w.landings;
    // each scope with what its state holds: the repo link, and the claim that cites it
    let scopes: [(String, bool, bool); 6] = [
        ("tag:v1.0.0".into(), false, false),
        ("tag:v2.0.0".into(), true, true),
        (format!("landing:{l1}"), false, false),
        (format!("landing:{l2}"), true, false),
        (format!("landing:{l3}"), true, true),
        (format!("landing:{}", &l2.to_string()[..12]), true, false),
    ];
    for (scope, linked, cites) in &scopes {
        let list = snap.links(links(scope)).unwrap();
        let aliases: Vec<&str> = list["links"]
            .as_array()
            .unwrap_or_else(|| panic!("{scope} {list:#}"))
            .iter()
            .map(|l| l["alias"].as_str().unwrap())
            .collect();
        let want: &[&str] = if *linked { &["core"] } else { &[] };
        assert_eq!(aliases, want, "{scope} {list:#}");
        let op = |op: &str, alias: Option<&str>| {
            snap.links(LinksRequest {
                op: Some(op.into()),
                alias: alias.map(String::from),
                ..links(scope)
            })
        };
        let refs = op("refs", None).unwrap();
        assert_eq!(
            refs.get("repos").is_some_and(|r| r[0].is_object()),
            *cites,
            "{scope} {refs:#}"
        );
        let shown = op("show", Some("core"));
        if *linked {
            assert_eq!(shown.unwrap()["link"]["alias"], json!("core"), "{scope}");
        } else {
            assert_eq!(shown.unwrap_err().code, "E_NOT_FOUND", "{scope}");
        }

        let t = snap.trace(trace(&c.claim, scope)).unwrap();
        assert_eq!(t["id"], json!(c.claim), "{scope} {t:#}");
        assert!(t.to_string().contains(&c.decision), "{scope} {t:#}");
        assert!(t.get("next").is_none() && t.get("reminder").is_none());

        let b = snap.brief(brief(&c.claim, scope)).unwrap();
        assert_tokenless(&b);
        assert_eq!(b["covers"], json!(1), "{scope} {b:#}");
        assert!(b.to_string().contains(&c.decision), "{scope} {b:#}");

        let t = snap.trace(trace(&c.citing, scope));
        let b = snap.brief(brief(&c.citing, scope));
        if *cites {
            assert_eq!(t.unwrap()["id"], json!(c.citing), "{scope}");
            let b = b.unwrap();
            assert_tokenless(&b);
            assert_eq!(b["links"][0]["alias"], json!("core"), "{scope} {b:#}");
        } else {
            let e = t.unwrap_err();
            assert_eq!(e.code, "E_UNKNOWN_BLOCK", "{scope} {e:#?}");
            assert_eq!(e.fix, "check the id with rdy_search", "{scope}");
            assert_eq!(b.unwrap_err().code, "E_UNKNOWN_BLOCK", "{scope}");
        }
    }

    // a pinned id reads under its version, with no scope or the same one
    let pinned = format!("{}@v1.0.0", c.claim);
    let want = snap.trace(trace(&c.claim, "tag:v1.0.0")).unwrap();
    assert_eq!(
        snap.trace(TraceRequest {
            id: pinned.clone(),
            ..Default::default()
        })
        .unwrap(),
        want
    );
    assert_eq!(snap.trace(trace(&pinned, "tag:v1.0.0")).unwrap(), want);
    let e = snap.trace(trace(&pinned, "tag:v2.0.0")).unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e:#?}");

    // a cut briefing keeps its budget and carries no cursor
    let whole = snap
        .brief(BriefRequest {
            ids: None,
            path: Some(c.claim.clone()),
            ..brief(&c.claim, "tag:v2.0.0")
        })
        .unwrap();
    assert!(whole.get("truncated").is_none(), "{whole:#}");
    let cut = snap
        .brief(BriefRequest {
            ids: Some(vec![c.claim.clone(), c.citing.clone(), c.decision.clone()]),
            max_tokens: Some(150),
            ..brief(&c.claim, "tag:v2.0.0")
        })
        .unwrap();
    assert_eq!(cut["truncated"], json!(true), "{cut:#}");
    assert_tokenless(&cut);
    let e = snap
        .brief(BriefRequest {
            max_tokens: Some(100_001),
            ..brief(&c.claim, "tag:v2.0.0")
        })
        .unwrap_err();
    assert_eq!(e.code, "E_LIMIT", "{e:#?}");

    // a view scope, a proposal scope and page are refused as read refuses them
    let read = |scope: Option<&str>, page: Option<&str>| {
        triple(
            snap.read(ReadRequest {
                id: "x".into(),
                scope: scope.map(String::from),
                page: page.map(String::from),
                ..Default::default()
            })
            .unwrap_err(),
        )
    };
    let proposal = format!("proposal:{}", c.w.proposal);
    for scope in ["work", "view:work", "inflight", proposal.as_str()] {
        let refused = [
            snap.links(links(scope)).map(drop),
            snap.trace(trace(&c.claim, scope)).map(drop),
            snap.brief(brief(&c.claim, scope)).map(drop),
        ];
        for got in refused {
            let e = got.unwrap_err();
            assert_eq!(e.code, "E_BAD_INPUT", "{scope} {e:#?}");
            if scope != proposal {
                assert_eq!(e.message, read(Some(scope), None).1, "{scope}");
            }
        }
    }
    // a holder has no canon, named or by default
    for scope in [Some("canon"), None] {
        let want = read(scope, None);
        let scope = scope.map(String::from);
        let refused = [
            snap.links(LinksRequest {
                scope: scope.clone(),
                ..Default::default()
            })
            .map(drop),
            snap.trace(TraceRequest {
                scope: scope.clone(),
                ..trace(&c.claim, "canon")
            })
            .map(drop),
            snap.brief(BriefRequest {
                scope: scope.clone(),
                ..brief(&c.claim, "canon")
            })
            .map(drop),
        ];
        for got in refused {
            assert_eq!(triple(got.unwrap_err()), want, "{scope:?}");
        }
    }
    let cursor = format!("{}:1", "ab".repeat(32));
    let want = read(Some("tag:v1.0.0"), Some(&cursor));
    let page = Some(cursor.clone());
    let refused = [
        snap.links(LinksRequest {
            page: page.clone(),
            ..links("tag:v1.0.0")
        })
        .map(drop),
        snap.trace(TraceRequest {
            page: page.clone(),
            ..trace(&c.claim, "tag:v1.0.0")
        })
        .map(drop),
        snap.brief(BriefRequest {
            page: page.clone(),
            ..brief(&c.claim, "tag:v1.0.0")
        })
        .map(drop),
    ];
    for got in refused {
        assert_eq!(triple(got.unwrap_err()), want);
    }
    // a request refuses a key it does not know
    assert!(serde_json::from_value::<LinksRequest>(json!({"brief": true})).is_err());
    assert!(serde_json::from_value::<TraceRequest>(json!({"id": "x", "brief": true})).is_err());
    assert!(serde_json::from_value::<BriefRequest>(json!({"brief": true})).is_err());
    drop(snap);
    h.close().unwrap();
}

/// On a project each entry gives the engine builder's reply on the same state.
#[test]
fn r65011_canon_reads_equal_the_builders() {
    let w = world();
    let r = Rdy::open(&w.path()).unwrap();
    let state = r.read();
    let links_want = tool_reads::links_reply(&state, &None, &Default::default()).unwrap();
    let root = state
        .materialized(&rdy_engine::Scope::Canon)
        .unwrap()
        .ids()
        .next()
        .unwrap()
        .to_string();
    let trace_want = tool_reads::trace_reply(
        &state,
        "canon",
        &None,
        &tool_reads::TraceInput {
            id: &root,
            ..Default::default()
        },
    )
    .unwrap();
    let ids = [root.clone()];
    let brief_want = tool_reads::brief_reply(
        &state,
        "canon",
        &None,
        &tool_reads::BriefInput {
            ids: Some(&ids),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    drop(state);
    r.close().unwrap();
    let h = StoreHandle::open(&w.path()).unwrap();
    let snap = h.snapshot().unwrap();
    assert_eq!(snap.links(LinksRequest::default()).unwrap(), links_want);
    assert_eq!(
        snap.trace(TraceRequest {
            id: root.clone(),
            ..Default::default()
        })
        .unwrap(),
        trace_want
    );
    let got = snap
        .brief(BriefRequest {
            ids: Some(vec![root]),
            ..Default::default()
        })
        .unwrap();
    assert_tokenless(&got);
    assert_eq!(got, brief_want);
    drop(snap);
    h.close().unwrap();
}

/// Every file under `dir`, by path relative to it.
fn files_under(dir: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                todo.push(path.clone());
            }
            out.insert(path.strip_prefix(dir).unwrap().to_path_buf());
        }
    }
    out
}

#[test]
fn r65011_library_brief_registers_no_token() {
    let c = cited_holder();
    // the token the briefing of these blocks has, from the engine itself
    let r = Rdy::open_holder(&c.w.holder()).unwrap();
    let state = r.read();
    let scope = state.resolve_scope("tag:v2.0.0").unwrap();
    let token = state
        .brief(
            &scope,
            &rdy_engine::Coverage {
                ids: vec![c.claim.clone()],
                path: None,
            },
            None,
        )
        .unwrap()
        .base
        .token;
    drop(state);
    r.close().unwrap();
    let plain = || {
        let h = StoreHandle::open_holder(&c.w.holder()).unwrap();
        drop(h.snapshot().unwrap());
        h.close().unwrap();
    };
    plain();
    let before = files_under(&c.w.holder());

    let h = StoreHandle::open_holder(&c.w.holder()).unwrap();
    let snap = h.snapshot().unwrap();
    let b = snap.brief(brief(&c.claim, "tag:v2.0.0")).unwrap();
    assert_tokenless(&b);
    assert!(!b.to_string().contains(&token), "{b:#}");
    drop(snap);
    h.close().unwrap();

    let after = files_under(&c.w.holder());
    assert_eq!(after, before);
    assert!(
        !after
            .iter()
            .any(|p| p.to_string_lossy().contains("session")),
        "{after:?}"
    );
}

#[test]
fn r65011_library_reads_write_nothing() {
    let c = cited_holder();
    let before = holder_state(&c.w.holder());
    assert!(!before.2.is_empty());
    let h = StoreHandle::open_holder(&c.w.holder()).unwrap();
    let snap = h.snapshot().unwrap();
    let [_, l2, _] = c.w.landings;
    for scope in ["tag:v2.0.0".to_string(), format!("landing:{l2}")] {
        snap.links(links(&scope)).unwrap();
        for (op, alias) in [("show", Some("core")), ("refs", None)] {
            snap.links(LinksRequest {
                op: Some(op.into()),
                alias: alias.map(String::from),
                ..links(&scope)
            })
            .unwrap();
        }
        snap.trace(TraceRequest {
            detail: Some(true),
            ..trace(&c.claim, &scope)
        })
        .unwrap();
        snap.brief(brief(&c.claim, &scope)).unwrap();
    }
    snap.brief(brief(&c.citing, "tag:v2.0.0")).unwrap();
    snap.links(links("canon")).unwrap_err();
    drop(snap);
    h.close().unwrap();
    assert_eq!(holder_state(&c.w.holder()), before);
}

/// A holder has no canon, so the `links` rows of a briefing there come from the scope's own
/// state: a block that cites a linked project briefs at its tag.
#[test]
fn r65011_holder_briefs_a_block_that_cites_a_link() {
    let c = cited_holder();
    let h = StoreHandle::open_holder(&c.w.holder()).unwrap();
    let snap = h.snapshot().unwrap();
    let b = snap.brief(brief(&c.citing, "tag:v2.0.0")).unwrap();
    assert_eq!(b["links"].as_array().map(Vec::len), Some(1), "{b:#}");
    assert_eq!(b["links"][0]["alias"], json!("core"), "{b:#}");
    drop(snap);
    h.close().unwrap();
}
