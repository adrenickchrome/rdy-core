//! The hub check reads through an in-memory overlay (D-ZNZZK "The reads", "Same results", O3).
//! `check_pushed_landing`, `pushed_tags`, `pushed_landings` and `pushed_check_context` read the
//! live holder under the overlay of the push's prepared move. Each read equals the old scratch
//! holder's read (`CheckedQuarantine::scratch_reads_for_test`, the oracle for one release), the
//! check writes nothing into the holder and no file anywhere, and only a push that carries a
//! removal, or a holder that moved after the check's snapshot, makes a scratch, in the directory
//! `StoreHandle::set_check_dir` names.
//!
//! The source projects are built with core calls and closed before an adapter handle opens a
//! store. Every hub read and write goes through the adapter.

use crate::hub_world::{
    AT, check, copy_dir, doc, export, land, moved, project, repo_of, session, tag, write_in,
};
use rdy_adapter::history::Signature;
use rdy_adapter::landing_check::CheckInputs;
use rdy_adapter::stream::StreamPurpose;
use rdy_adapter::sync::{CanonMove, CheckedQuarantine, Moved};
use rdy_adapter::{Hash, RdyError, RepoId, Snapshot, StoreHandle};
use rdy_engine::Rdy;
use rdy_engine::redaction::RedactInput;
use rdy_model::{Provenance, Role};
use rdy_store::LandRequest;
use serde_json::json;
use std::cell::Cell;
use std::fmt::Debug;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------------------------
// the oracle

/// An error as its code, message and fix: two paths agree on an error when these agree.
fn triple(e: &RdyError) -> (String, String, String) {
    (e.code.to_string(), e.message.clone(), e.fix.clone())
}

/// Runs `read`, a read of the push `q`, on the overlay path and then on the scratch oracle
/// (`scratch_reads_for_test`), requires the two to agree (the value, or the error's code,
/// message and fix), and returns the overlay's.
pub(crate) fn agree<T: PartialEq + Debug>(
    q: &CheckedQuarantine,
    read: impl Fn() -> Result<T, RdyError>,
) -> Result<T, RdyError> {
    let overlay = read();
    let scratch = q.scratch_reads_for_test(&read);
    match (&overlay, &scratch) {
        (Ok(a), Ok(b)) => assert_eq!(a, b, "the overlay read differs from the scratch read"),
        (Err(a), Err(b)) => assert_eq!(
            triple(a),
            triple(b),
            "the overlay error differs from the scratch error"
        ),
        _ => panic!("one path failed: overlay {overlay:?}, scratch {scratch:?}"),
    }
    COMPARED.with(|n| n.set(n.get() + 1));
    overlay
}

thread_local! {
    /// Whether the scenario helpers of `sync.rs` run each read on both paths (this thread only).
    static BOTH: Cell<bool> = const { Cell::new(false) };
    /// How many reads `agree` compared on this thread.
    static COMPARED: Cell<usize> = const { Cell::new(0) };
}

/// Whether the scenario helpers run each read on both paths ([`agree`]) on this thread.
pub(crate) fn both_paths() -> bool {
    BOTH.with(Cell::get)
}

/// Turns [`both_paths`] on for this thread until it drops.
struct BothPaths;

impl BothPaths {
    fn on() -> BothPaths {
        BOTH.with(|b| b.set(true));
        BothPaths
    }
}

impl Drop for BothPaths {
    fn drop(&mut self) {
        BOTH.with(|b| b.set(false));
    }
}

fn compared() -> usize {
    COMPARED.with(Cell::get)
}

/// Every existing `scc6_*`, `pql_*`, `pqt_*` and `hl1_*` scenario of `sync.rs` runs with each
/// read of a checked push on both paths: the readiness rows, the policy verdict,
/// `assessment_matches`, the tags, the landings and the check context all agree.
#[test]
fn r6505_overlay_reads_equal_the_scratch_reads() {
    let _both = BothPaths::on();
    let mut read_any = 0;
    for (name, scenario) in crate::sync::SCENARIOS {
        let before = compared();
        scenario();
        if compared() > before {
            read_any += 1;
        }
        eprintln!("{name}: {} reads compared", compared() - before);
    }
    assert!(
        read_any >= 10,
        "the scenarios compared reads in only {read_any} of them"
    );
}

// ---------------------------------------------------------------------------------------------
// the four reads of one push

/// A signature of `subject` by an agent; its bytes are not checked here.
fn loose_signature(subject: Hash) -> Signature {
    Signature {
        subject,
        namespace: "rdy-approval-v1".into(),
        statement: b"r6505".to_vec(),
        sig: b"not checked here".to_vec(),
        signed_by: Provenance {
            actor: "agent:s".into(),
            run: None,
            role: Role::Approver,
            at_ms: 7,
        },
    }
}

/// Read `i` of the four reads of the push `q` on `s` over `landings`, in this order: the check
/// of each landing, the pushed tags, the facts of every landing, and the check context of a
/// signature of each landing. False when `i` is past the last.
fn one_read(
    i: usize,
    s: &Snapshot,
    q: &CheckedQuarantine,
    landings: &[Hash],
    inputs: &CheckInputs,
) -> bool {
    let n = landings.len();
    if i < n {
        s.check_pushed_landing(q, landings[i], inputs).unwrap();
    } else if i == n {
        s.pushed_tags(q).unwrap();
    } else if i == n + 1 {
        assert_eq!(s.pushed_landings(q, landings).unwrap().len(), n);
    } else if i < 2 * n + 2 {
        let sig = loose_signature(landings[i - n - 2]);
        s.pushed_check_context(q, &sig).unwrap();
    } else {
        return false;
    }
    true
}

/// The four reads of `q` on `s` on both paths, required to agree.
fn reads_agree(s: &Snapshot, q: &CheckedQuarantine, landings: &[Hash], inputs: &CheckInputs) {
    for l in landings {
        agree(q, || s.check_pushed_landing(q, *l, inputs)).unwrap();
        let sig = loose_signature(*l);
        agree(q, || s.pushed_check_context(q, &sig)).unwrap();
    }
    agree(q, || s.pushed_tags(q)).unwrap();
    let facts = agree(q, || s.pushed_landings(q, landings)).unwrap();
    assert_eq!(facts.len(), landings.len());
}

// ---------------------------------------------------------------------------------------------
// seed, extend and force

/// Project P lands `p1` and tags it v1.0.0; Q, a copy of P at `p1`, lands `q2` and tags it
/// v3.0.0; P lands `p2` and tags it v2.0.0. Canon histories: P at p1, P at p2 less p1, Q at q2
/// less p1. The gate inputs are P's.
struct Kinds {
    dir: tempfile::TempDir,
    repo: RepoId,
    p1: Hash,
    p2: Hash,
    q2: Hash,
    e1: PathBuf,
    e2: PathBuf,
    eq: PathBuf,
    inputs: CheckInputs,
}

impl Kinds {
    fn holder(&self, name: &str) -> StoreHandle {
        StoreHandle::create_holder(&self.dir.path().join(name), self.repo).unwrap()
    }
}

fn kinds() -> Kinds {
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let qd = dir.path().join("q");
    let mut p = project(&pd);
    let repo = repo_of(&p);
    doc(&mut p, "w0", "Canon", "The hub keeps one canon.");
    let p1 = land(&mut p, "w0");
    tag(&mut p, "v1.0.0");
    p.close().unwrap();
    copy_dir(&pd, &qd);
    let mut p = Rdy::open(&pd).unwrap();
    doc(&mut p, "w1", "Extend", "The canon moves forward.");
    let p2 = land(&mut p, "w1");
    tag(&mut p, "v2.0.0");
    let inputs = CheckInputs::of_state(&p.read());
    p.close().unwrap();
    let mut q = Rdy::open(&qd).unwrap();
    doc(&mut q, "w2", "Sibling", "A chain beside canon.");
    let q2 = land(&mut q, "w2");
    tag(&mut q, "v3.0.0");
    q.close().unwrap();
    let at = |n: &str| dir.path().join(format!("{n}.rdysync"));
    let canon = StreamPurpose::CanonHistory;
    export(&pd, canon, p1, None, &at("e1"));
    export(&pd, canon, p2, Some(p1), &at("e2"));
    export(&qd, canon, q2, Some(p1), &at("eq"));
    Kinds {
        repo,
        p1,
        p2,
        q2,
        e1: at("e1"),
        e2: at("e2"),
        eq: at("eq"),
        inputs,
        dir,
    }
}

/// Moves the push of `path` into `h` with `mv`, expecting `expected`.
fn push(h: &StoreHandle, path: &Path, mv: CanonMove, expected: Option<Hash>, tip: Hash) {
    let s = h.snapshot().unwrap();
    let c = check(&s, &[path]).unwrap();
    assert_eq!(h.move_canon(&c, mv, expected).unwrap(), moved(tip));
}

/// The four reads of `q` on `s` agree, through the overlay, for a move that the snapshot's
/// canon makes a seed (`tip` none), an extend or a force (`holds`).
fn kind_agrees(
    s: &Snapshot,
    q: &CheckedQuarantine,
    landings: &[Hash],
    inputs: &CheckInputs,
    tip: Option<Hash>,
    holds: bool,
) {
    assert_eq!(s.canon(), tip);
    if tip.is_some() {
        assert_eq!(s.canon_chain(q).unwrap().holds_expected, holds);
    }
    assert!(
        q.overlay(s).unwrap().is_some(),
        "a push without a removal reads through the overlay"
    );
    reads_agree(s, q, landings, inputs);
}

/// Seed, extend and force, each of a pushed chain onto a tagged base and of a chain the holder
/// keeps under `held/`: the four reads through the overlay equal the scratch's.
#[test]
fn r6505_each_move_kind_reads_the_same() {
    let _clock = rdy_engine::pin_clock(AT);
    let k = kinds();
    let all = [k.p1, k.p2, k.q2];

    // seed: a pushed chain that carries a tag; and a held chain on a holder with no canon
    let h = k.holder("seed");
    let s = h.snapshot().unwrap();
    let q = check(&s, &[&k.e1]).unwrap();
    kind_agrees(&s, &q, &[k.p1], &k.inputs, None, false);
    drop((s, q));
    push(&h, &k.e1, CanonMove::Hold, None, k.p1);
    let s = h.snapshot().unwrap();
    assert_eq!(s.canon(), None);
    let q = s.check_stored_head(k.p1).unwrap();
    kind_agrees(&s, &q, &[k.p1], &k.inputs, None, false);
    drop((s, q));

    // extend: onto the tagged p1; and p2 held beside it
    let h = k.holder("extend");
    push(&h, &k.e1, CanonMove::Seed, None, k.p1);
    let s = h.snapshot().unwrap();
    assert_eq!(s.tags().unwrap().len(), 1, "the base is tagged");
    let q = check(&s, &[&k.e2]).unwrap();
    kind_agrees(&s, &q, &[k.p1, k.p2], &k.inputs, Some(k.p1), true);
    drop((s, q));
    push(&h, &k.e2, CanonMove::Hold, Some(k.p1), k.p2);
    let s = h.snapshot().unwrap();
    let q = s.check_stored_head(k.p2).unwrap();
    kind_agrees(&s, &q, &[k.p1, k.p2], &k.inputs, Some(k.p1), true);
    drop((s, q));

    // force: Q's chain onto the tagged p2; and q2 held beside it
    let h = k.holder("force");
    push(&h, &k.e1, CanonMove::Seed, None, k.p1);
    push(&h, &k.e2, CanonMove::Extend, Some(k.p1), k.p2);
    let s = h.snapshot().unwrap();
    assert_eq!(s.tags().unwrap().len(), 2, "the base is tagged");
    let q = check(&s, &[&k.eq]).unwrap();
    kind_agrees(&s, &q, &all, &k.inputs, Some(k.p2), false);
    drop((s, q));
    push(&h, &k.eq, CanonMove::Hold, Some(k.p2), k.q2);
    let s = h.snapshot().unwrap();
    let q = s.check_stored_head(k.q2).unwrap();
    kind_agrees(&s, &q, &all, &k.inputs, Some(k.p2), false);
}

// ---------------------------------------------------------------------------------------------
// a holder that moved after the snapshot

/// A push checked on a snapshot, and another take that moves the holder before the first read:
/// the push has no overlay, its four reads equal the oracle's and are of the snapshot's holder,
/// and they share one scratch, made in the directory `set_check_dir` names.
#[test]
fn r66013_a_moved_holder_uses_the_scratch() {
    let _clock = rdy_engine::pin_clock(AT);
    let k = kinds();
    let cd = k.dir.path().join("check");
    std::fs::create_dir(&cd).unwrap();
    let h = k.holder("moved");
    h.set_check_dir(&cd);
    push(&h, &k.e1, CanonMove::Seed, None, k.p1);
    let s = h.snapshot().unwrap();
    let q = check(&s, &[&k.e2]).unwrap();
    // another take: Q's tagged chain, held beside canon
    push(&h, &k.eq, CanonMove::Hold, Some(k.p1), k.q2);
    assert!(
        q.overlay(&s).unwrap().is_none(),
        "a holder that moved has no overlay"
    );
    assert!(entries(&cd).is_empty());

    s.check_pushed_landing(&q, k.p2, &k.inputs).unwrap();
    let made = entries(&cd);
    assert_eq!(made.len(), 1, "{made:?}");
    assert!(made[0].starts_with("rdy-landing-check-"), "{made:?}");
    reads_agree(&s, &q, &[k.p1, k.p2], &k.inputs);
    // the other take's tag is not in the snapshot's holder
    let carried: Vec<String> = s
        .pushed_tags(&q)
        .unwrap()
        .into_iter()
        .map(|(_, t)| t.name)
        .collect();
    assert_eq!(carried, ["v2.0.0"]);
    assert_eq!(entries(&cd), made, "the scratch is made once");
    drop(q);
    assert!(
        entries(&cd).is_empty(),
        "the scratch goes with the quarantine"
    );
    drop(s);
    h.close().unwrap();
}

// ---------------------------------------------------------------------------------------------
// the check writes nothing

/// The holder at `root` as its store reads it once closed: the log end, a digest of every index
/// table, and every ref.
type HolderState = (String, Hash, Vec<(String, Vec<u8>)>);

fn holder_state(root: &Path) -> HolderState {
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

/// How a case checks its push on a snapshot.
type Quarantine<'a> = dyn Fn(&Snapshot) -> CheckedQuarantine + 'a;

/// The entries of directory `dir`.
fn entries(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

/// After each of the four reads of an extend, a force and a stored head, the holder's log end,
/// index digest and refs are those before, and the check directory holds no file.
#[test]
fn r6505_the_check_writes_nothing() {
    let _clock = rdy_engine::pin_clock(AT);
    let k = kinds();
    let root = k.dir.path().join("hub");
    let cd = k.dir.path().join("check");
    std::fs::create_dir(&cd).unwrap();
    let h = StoreHandle::create_holder(&root, k.repo).unwrap();
    push(&h, &k.e1, CanonMove::Seed, None, k.p1);
    push(&h, &k.e2, CanonMove::Hold, Some(k.p1), k.p2);
    h.close().unwrap();
    let before = holder_state(&root);
    assert_eq!(
        holder_state(&root),
        before,
        "an open and a close write nothing"
    );

    let cases: [(&str, &Quarantine<'_>, Vec<Hash>); 3] = [
        ("extend", &|s| check(s, &[&k.e2]).unwrap(), vec![k.p1, k.p2]),
        ("force", &|s| check(s, &[&k.eq]).unwrap(), vec![k.p1, k.q2]),
        (
            "stored head",
            &|s| s.check_stored_head(k.p2).unwrap(),
            vec![k.p1, k.p2],
        ),
    ];
    for (name, quarantine, landings) in &cases {
        for read in 0.. {
            // one read of the four on a fresh handle, quarantine and overlay
            let h = StoreHandle::open_holder(&root).unwrap();
            h.set_check_dir(&cd);
            let s = h.snapshot().unwrap();
            let q = quarantine(&s);
            let ran = one_read(read, &s, &q, landings, &k.inputs);
            assert!(q.overlay(&s).unwrap().is_some(), "{name} reads in memory");
            assert!(entries(&cd).is_empty(), "{name}: no file in the check dir");
            drop((q, s));
            h.close().unwrap();
            assert_eq!(holder_state(&root), before, "{name}: read {read} wrote");
            if !ran {
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// no file budget

/// A project with `n` landings, each of one doc, and its canon history; then one more landing
/// and its increment.
struct Big {
    dir: tempfile::TempDir,
    repo: RepoId,
    tip: Hash,
    next: Hash,
    all: PathBuf,
    inc: PathBuf,
    inputs: CheckInputs,
}

fn big(n: usize) -> Big {
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let mut p = project(&pd);
    let repo = repo_of(&p);
    let mut tip = None;
    for i in 0..n {
        write_in(
            &mut p,
            "w",
            json!([{"op": "create", "type": "doc", "fields": {"title": format!("D{i}"), "doc_type": "page"}}]),
        );
        tip = Some(land(&mut p, "w"));
    }
    let tip = tip.unwrap();
    p.close().unwrap();
    let all = dir.path().join("all.rdysync");
    export(&pd, StreamPurpose::CanonHistory, tip, None, &all);
    let mut p = Rdy::open(&pd).unwrap();
    doc(&mut p, "w", "Next", "One more landing.");
    let next = land(&mut p, "w");
    let inputs = CheckInputs::of_state(&p.read());
    p.close().unwrap();
    let inc = dir.path().join("inc.rdysync");
    export(&pd, StreamPurpose::CanonHistory, next, Some(tip), &inc);
    Big {
        dir,
        repo,
        tip,
        next,
        all,
        inc,
        inputs,
    }
}

/// A holder of 1,000 landings whose check directory does not exist, so a scratch fails: the
/// four reads of a push without a removal still pass, and the overlay's rows and bytes stay
/// within a bound of the push's own records.
#[test]
fn r6505_no_file_budget_outside_the_holder() {
    let _clock = rdy_engine::pin_clock(AT);
    const N: usize = 1_000;
    let b = big(N);
    let h = StoreHandle::create_holder(&b.dir.path().join("hub"), b.repo).unwrap();
    push(&h, &b.all, CanonMove::Seed, None, b.tip);
    let missing = b.dir.path().join("no such dir");
    h.set_check_dir(&missing);
    let s = h.snapshot().unwrap();
    let q = check(&s, &[&b.inc]).unwrap();
    let landings = [b.tip, b.next];
    for l in landings {
        s.check_pushed_landing(&q, l, &b.inputs).unwrap();
        s.pushed_check_context(&q, &loose_signature(l)).unwrap();
    }
    s.pushed_tags(&q).unwrap();
    assert_eq!(s.pushed_landings(&q, &landings).unwrap().len(), 2);
    assert!(!missing.exists());
    // a scratch would fail here: the oracle path proves the reads above took none
    assert_eq!(
        q.scratch_reads_for_test(|| s.check_pushed_landing(&q, b.next, &b.inputs))
            .unwrap_err()
            .code,
        "E_IO"
    );

    let o = q.overlay(&s).unwrap().expect("the push has an overlay");
    let records = q.facts().objects.len();
    let push_bytes = std::fs::metadata(&b.inc).unwrap().len() as usize;
    eprintln!(
        "overlay: {} rows, {} bytes; push: {records} records, {push_bytes} bytes",
        o.row_count(),
        o.bytes()
    );
    // each record writes a bounded number of rows; the refs and the features add a few
    let row_bound = 16 * (records + 4);
    let byte_bound = 4 * push_bytes + 16 * 1024;
    assert!(o.row_count() <= row_bound, "{} rows", o.row_count());
    assert!(o.bytes() <= byte_bound, "{} bytes", o.bytes());
    assert!(row_bound < N, "the bound follows the push, not the holder");
    drop((q, s));
    h.close().unwrap();
}

// ---------------------------------------------------------------------------------------------
// a removal keeps a scratch, in the named directory

/// Lands one removal of every version of block `target` in a landing of its own; returns it.
fn remove(r: &mut Rdy, target: &str) -> Hash {
    let s = session(Role::Writer);
    let req = r
        .redact(
            &s,
            RedactInput {
                targets: vec![target.to_string()],
                reason_class: "secret".into(),
                reason: "a leaked code".into(),
                dry_run: false,
            },
        )
        .unwrap();
    assert!(req.redaction.is_some());
    let p = r.propose(&s, "work", "Remove the code", None).unwrap();
    let version: Hash = p.id.parse().unwrap();
    r.seal_open().unwrap();
    r.store_mut().set_held(false).unwrap();
    r.store_mut()
        .land_atomic(LandRequest {
            proposal: version,
            accept: None,
            approver: Provenance {
                actor: "human:t".into(),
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
    r.store().reader().canon_head().unwrap().unwrap()
}

/// A push that carries a removal has no overlay: its check makes a scratch under the directory
/// `set_check_dir` names, with the `rdy-landing-check-` prefix, and removes it when the checked
/// quarantine drops.
#[test]
fn r6505_a_removal_uses_the_named_directory() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let mut r = project(&pd);
    let repo = repo_of(&r);
    let w = doc(&mut r, "work", "Intro", "Public words.");
    let secret = write_in(
        &mut r,
        "work",
        json!([{"op": "create", "type": "prose", "id": "$x", "parent": w.created["$s"], "body": "The launch code is ZEBRA-7731."}]),
    );
    let l1 = land(&mut r, "work");
    r.close().unwrap();
    let e1 = dir.path().join("e1.rdysync");
    export(&pd, StreamPurpose::CanonHistory, l1, None, &e1);
    let h = StoreHandle::create_holder(&dir.path().join("hub"), repo).unwrap();
    push(&h, &e1, CanonMove::Seed, None, l1);
    let mut r = Rdy::open(&pd).unwrap();
    let l2 = remove(&mut r, &secret.created["$x"]);
    let inputs = CheckInputs::of_state(&r.read());
    r.close().unwrap();
    let e2 = dir.path().join("e2.rdysync");
    export(&pd, StreamPurpose::CanonHistory, l2, Some(l1), &e2);

    let cd = dir.path().join("check");
    std::fs::create_dir(&cd).unwrap();
    h.set_check_dir(&cd);
    let s = h.snapshot().unwrap();
    let q = check(&s, &[&e2]).unwrap();
    assert!(q.overlay(&s).unwrap().is_none(), "a removal has no overlay");
    assert!(entries(&cd).is_empty());
    s.check_pushed_landing(&q, l2, &inputs).unwrap();
    let made = entries(&cd);
    assert_eq!(made.len(), 1, "{made:?}");
    assert!(made[0].starts_with("rdy-landing-check-"), "{made:?}");
    // the scratch is kept with the quarantine
    s.pushed_landings(&q, &[l2]).unwrap();
    assert_eq!(entries(&cd), made);
    drop(q);
    assert!(
        entries(&cd).is_empty(),
        "the scratch goes with the quarantine"
    );
    drop(s);
    assert_eq!(
        h.move_canon(
            &check(&h.snapshot().unwrap(), &[&e2]).unwrap(),
            CanonMove::Extend,
            Some(l1)
        )
        .unwrap(),
        Moved::Moved { tip: l2 }
    );
    h.close().unwrap();
}
