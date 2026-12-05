//! r6704 (D-5Y276 (b), D-FAPGJ, D-KE83X, D-FNRXT): a pull with the cursor of the receiver's
//! last complete pull walks from the root down to the first held landing, and finds the later
//! attachments of held records by one scan of the log from the cursor's place.
//!
//! The batch does not change: with the receiver's holdings as `known`, a cursor pull gives the
//! full walk's batch. A cursor the source cannot trust (another repo, another FORMAT digest, an
//! end inside a frame or past the sealed log, a changed frame hash, a force move or a removal
//! apply after the end, a malformed cursor) gives the one walk's batch and its reads. A
//! compaction keeps the cursor.
use crate::carried_fixture;
use crate::redaction_fixture;

use rdy_model::plan::{Plan, PlanSeal};
use rdy_model::redaction::RedactTarget;
use rdy_model::signature::Signature;
use rdy_model::*;
use rdy_store::closure::{
    END_OF_LOG, PreparedClosure, PullCursor, StoreSource, count_cursor_walks_for_tests,
    count_walk_reads_for_tests, full_closure_for_test, prepared_history_closure_before,
    prepared_history_closure_since, pull_cursor, write_batch,
};
use rdy_store::hub_canon::{Replaced, ReplacedKind, replaced_ref};
use rdy_store::kinds;
use rdy_store::object_refs::ObjectKey;
use rdy_store::segment::Location;
use rdy_store::sync_stream::{StreamHeader, StreamPurpose};
use rdy_store::take_batch::FetchTarget;
use rdy_store::{Store, StoreReader};
use redaction_fixture::{FixtureOptions, Proof, RequestSpec, authorized_batch_fixture, enc};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::path::{Path, PathBuf};

const CANON: StreamPurpose = StreamPurpose::CanonHistory;

fn prov(role: Role) -> Provenance {
    Provenance {
        actor: if role == Role::Approver {
            "human:a".into()
        } else {
            "agent:w".into()
        },
        run: None,
        role,
        at_ms: 1,
    }
}

fn key(kind: u8, hash: Hash) -> ObjectKey {
    ObjectKey { kind, hash }
}

fn block(n: u32, body: &str) -> Block {
    Block {
        id: BlockId::parse(&format!("b-{n:05}")).unwrap(),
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

fn figure(n: u32, body: &str, manifest: Hash) -> Block {
    Block {
        block_type: "figure".into(),
        fields: BTreeMap::from([("blob".to_string(), FieldValue::Str(manifest.to_string()))]),
        ..block(n, body)
    }
}

fn change_in(view: &str, ops: Vec<Op>, intent: Option<Hash>) -> Change {
    Change {
        view: view.into(),
        ops,
        deps: vec![],
        provenance: prov(Role::Writer),
        justification: None,
        message: "change".into(),
        links: ChangeLinks {
            intent,
            ..ChangeLinks::default()
        },
        read_identity: None,
    }
}

/// Commits `ops` to view `view`, proposes and lands it. Returns the landing.
fn land_in(s: &mut Store, view: &str, ops: Vec<Op>, intent: Option<Hash>) -> Hash {
    s.commit_to_view(view, change_in(view, ops, intent))
        .unwrap();
    let p = s.propose(view, "p", prov(Role::Writer)).unwrap();
    s.land(&p, prov(Role::Approver)).unwrap()
}

/// Lands one change that creates block `n`.
fn land(s: &mut Store, n: u32) -> Hash {
    land_in(
        s,
        "work",
        vec![Op::Create {
            block: block(n, &format!("claim {n}")),
        }],
        None,
    )
}

fn sig(subject: Hash, n: u8) -> Signature {
    Signature {
        subject,
        namespace: "rdy-approval-v1".into(),
        statement: format!("statement {n}").into_bytes(),
        sig: vec![n],
        signed_by: prov(Role::Approver),
    }
}

fn answer(targets: Vec<Hash>) -> Answer {
    Answer {
        item: "P-x@1".into(),
        act: AnswerAct::Confirm,
        option: None,
        label: None,
        options: vec![],
        card_hash: None,
        targets,
        person: prov(Role::Approver),
        relayed_by: None,
        relay_evidence: None,
        evidence_kind: None,
        note: None,
    }
}

fn intent(angle: &str) -> Intent {
    Intent {
        stable: None,
        prev: None,
        actor: "agent:w".into(),
        run: None,
        view: "work".into(),
        area: None,
        blocks: vec![],
        angle: angle.into(),
        expires_at_ms: 100,
        status: IntentStatus::Open,
        at_ms: 1,
    }
}

fn check_request(change: Option<Hash>, version: Option<Hash>) -> check_request::CheckRequest {
    check_request::CheckRequest {
        check: "c".into(),
        subject: check_request::CheckSubject {
            blocks: vec![],
            change,
            version,
            code: None,
        },
        scope: "s".into(),
        case_hash: Hash([74; 32]),
        mode: check_request::CheckMode::Author,
        reason: None,
        requested_by: prov(Role::Writer),
        relayed_by: None,
        relay: None,
    }
}

fn check_review(request: Hash) -> Review {
    Review {
        subject: ReviewSubject::Check { request },
        case_hash: Some(Hash([74; 32])),
        verdict: Verdict::Pass,
        reason: String::new(),
        citations: vec![],
        provenance: prov(Role::Writer),
    }
}

/// Writes the sealed plan of `landing`, whose version is `version`, as the plan writers do.
fn seal_plan(s: &mut Store, landing: Hash, version: Hash) -> Hash {
    let p = Plan {
        stable: None,
        prev: None,
        view: "work".into(),
        proposal: Some(version),
        answers: vec![],
        heads: vec![],
        provenance: prov(Role::Writer),
        seal: Some(PlanSeal {
            landing,
            version,
            decisions: vec![],
            items: vec![],
        }),
        read_identity: None,
    };
    let frames = vec![
        rdy_store::codec::item_new(kinds::PLAN, &p),
        (
            kinds::REF_UPDATE,
            enc(&kinds::RefUpdate {
                name: format!("plan/{}", p.view),
                value: p.id().0.to_vec(),
                at: Location {
                    segment: 0,
                    offset: 0,
                },
            }),
        ),
    ];
    write_held(s, frames);
    p.id()
}

/// Writes `frames` as one sealed batch through the store's guarded writer.
fn write_held(s: &mut Store, frames: Vec<(u8, Vec<u8>)>) {
    s.set_held(true).unwrap();
    s.write_guarded_for_tests(frames).unwrap();
    s.seal(vec![]).unwrap();
    s.set_held(false).unwrap();
}

/// Attachments of `landing` and its first change before a pull: a dispute and its resolution,
/// a check request and its review, an answer, a signature and a plan of another view. They are
/// history the receiver holds, and they use the store features a later attachment needs: the
/// first use of a feature after the cursor's end changes the FORMAT digest, which refuses it.
fn warm(s: &mut Store, landing: Hash) {
    let change = s.landing(&landing).unwrap().changes[0];
    let dispute = s
        .put(
            kinds::DISPUTE,
            &dispute::Dispute {
                landing,
                opened_by: prov(Role::Approver),
                reason: "early".into(),
                at_ms: 2,
            },
        )
        .unwrap();
    s.put(
        kinds::DISPUTE_RESOLUTION,
        &dispute::DisputeResolution {
            dispute,
            outcome: dispute::DisputeOutcome::Withdrawn,
            by: prov(Role::Approver),
            correction: None,
        },
    )
    .unwrap();
    let mut early = check_request(Some(change), None);
    early.check = "early".into();
    let early = s.put(kinds::CHECK_REQUEST, &early).unwrap();
    s.put(kinds::REVIEW, &check_review(early)).unwrap();
    let mut a = answer(vec![landing]);
    a.item = "P-early@1".into();
    s.put_answer(&a).unwrap();
    s.put_signature(&sig(landing, 0)).unwrap();
    let p = Plan {
        stable: None,
        prev: None,
        view: "early".into(),
        proposal: None,
        answers: vec![],
        heads: vec![],
        provenance: prov(Role::Writer),
        seal: None,
        read_identity: None,
    };
    let frames = vec![
        rdy_store::codec::item_new(kinds::PLAN, &p),
        (
            kinds::REF_UPDATE,
            enc(&kinds::RefUpdate {
                name: format!("plan/{}", p.view),
                value: p.id().0.to_vec(),
                at: Location {
                    segment: 0,
                    offset: 0,
                },
            }),
        ),
    ];
    write_held(s, frames);
}

fn records(p: &PreparedClosure) -> BTreeSet<ObjectKey> {
    p.history.records.iter().copied().collect()
}

/// The cursor of a complete pull that ends now, with that end.
fn cursor_now(s: &Store) -> (Vec<u8>, Location) {
    let reader = s.reader();
    let end = s.log_end();
    let repo = reader.repo_id().unwrap().unwrap();
    (pull_cursor(&reader, repo, end).unwrap(), end)
}

/// What the receiver holds after a complete pull of `root` as the log stood at `at`: every
/// record of the full walk's batch, with nothing known and no base.
fn holdings(reader: &StoreReader, root: Hash, at: Location) -> BTreeSet<ObjectKey> {
    let p = full_closure_for_test(reader, CANON, root, &BTreeSet::new(), None, at).unwrap();
    records(&p)
}

/// The pull of `root` above `base` with `cursor`, less `held`, and how many walks took the
/// cursor. Its batch is the full walk's of the same `held` and `base`.
fn cursor_pull(
    reader: &StoreReader,
    root: Hash,
    base: Hash,
    held: &BTreeSet<ObjectKey>,
    cursor: &[u8],
) -> (PreparedClosure, u64) {
    let (p, walks) = count_cursor_walks_for_tests(|| {
        prepared_history_closure_since(
            reader,
            CANON,
            root,
            held,
            Some(base),
            Some(cursor),
            END_OF_LOG,
        )
        .unwrap()
    });
    let full = full_closure_for_test(reader, CANON, root, held, Some(base), END_OF_LOG).unwrap();
    assert_eq!(p, full, "root {root} base {base}");
    (p, walks)
}

/// A project of three landings around a claim, a figure with a blob and an intent, with a view
/// `draft` forked from the second and a change pending in view `late`. The receiver pulled
/// the third: returns the cursor of that pull and its end.
struct Rich {
    _d: tempfile::TempDir,
    path: PathBuf,
    s: Store,
    ls: Vec<Hash>,
    claim: Block,
    manifest: Hash,
    intent: Hash,
    cursor: Vec<u8>,
    at: Location,
    /// The cursor of an earlier pull, of the second landing, and its end.
    older: (Vec<u8>, Location),
}

fn rich() -> Rich {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p");
    let mut s = Store::create(&path).unwrap();
    let i = s.put(kinds::INTENT, &intent("write the claims")).unwrap();
    let manifest = s.put_blob(&b"figure bytes ".repeat(20)).unwrap();
    let claim = block(1, "claim one");
    let l1 = land_in(
        &mut s,
        "work",
        vec![
            Op::Create {
                block: claim.clone(),
            },
            Op::Create {
                block: figure(2, "a figure", manifest),
            },
        ],
        Some(i),
    );
    warm(&mut s, l1);
    let l2 = land(&mut s, 3);
    let older = cursor_now(&s);
    let l3 = land(&mut s, 4);
    s.view_create("draft", Some(l2), None, false, &prov(Role::Writer))
        .unwrap();
    s.commit_to_view(
        "draft",
        change_in(
            "draft",
            vec![Op::Create {
                block: block(9, "draft"),
            }],
            Some(i),
        ),
    )
    .unwrap();
    // a change pending in view `late` before the pull: it lands after it
    s.commit_to_view(
        "late",
        change_in(
            "late",
            vec![Op::Create {
                block: block(20, "late claim"),
            }],
            None,
        ),
    )
    .unwrap();
    let (cursor, at) = cursor_now(&s);
    Rich {
        _d: d,
        path,
        s,
        ls: vec![l1, l2, l3],
        claim,
        manifest,
        intent: i,
        cursor,
        at,
        older,
    }
}

#[test]
fn r6704_cursor_walk_equals_the_full_walk() {
    let mut r = rich();
    let [l1, l2, l3] = [r.ls[0], r.ls[1], r.ls[2]];
    let held = holdings(&r.s.reader(), l3, r.at);
    // nothing new: the batch is empty, as the full walk's is
    let (p, walks) = cursor_pull(&r.s.reader(), l3, l3, &held, &r.cursor);
    assert!(p.history.records.is_empty(), "{p:?}");
    assert_eq!(walks, 1);

    // new landings above the held tip: an update whose base version is held, a figure update
    // that keeps its blob, a landing that names the held intent again
    let l4 = land_in(
        &mut r.s,
        "work",
        vec![Op::Update {
            base: r.claim.version_hash(),
            block: block(1, "claim one, again"),
        }],
        None,
    );
    let l5 = land_in(
        &mut r.s,
        "work",
        vec![Op::Update {
            base: figure(2, "a figure", r.manifest).version_hash(),
            block: figure(2, "a figure, recaptioned", r.manifest),
        }],
        Some(r.intent),
    );
    // later attachments of the held landings, their change and their version
    let c1 = r.s.landing(&l1).unwrap().changes[0];
    let v1 = r.s.landing(&l1).unwrap().proposal;
    let answered = r.s.put_answer(&answer(vec![l1])).unwrap();
    let signed = r.s.put_signature(&sig(l2, 1)).unwrap();
    let on_change =
        r.s.put(kinds::CHECK_REQUEST, &check_request(Some(c1), None))
            .unwrap();
    let reviewed = r.s.put(kinds::REVIEW, &check_review(on_change)).unwrap();
    let on_version =
        r.s.put(kinds::CHECK_REQUEST, &check_request(None, Some(v1)))
            .unwrap();
    let tag =
        r.s.put_tag(&Tag {
            name: "v1".into(),
            landing: l1,
            message: None,
            tagged_by: prov(Role::Approver),
        })
        .unwrap();
    let tag_answer = r.s.put_answer(&answer(vec![tag])).unwrap();
    let dispute =
        r.s.put(
            kinds::DISPUTE,
            &dispute::Dispute {
                landing: l2,
                opened_by: prov(Role::Approver),
                reason: "wrong".into(),
                at_ms: 3,
            },
        )
        .unwrap();
    let resolution =
        r.s.put(
            kinds::DISPUTE_RESOLUTION,
            &dispute::DisputeResolution {
                dispute,
                outcome: dispute::DisputeOutcome::Withdrawn,
                by: prov(Role::Approver),
                correction: None,
            },
        )
        .unwrap();
    let sealed = seal_plan(&mut r.s, l1, v1);
    let l6 = land(&mut r.s, 6);
    let reader = r.s.reader();
    for root in [l4, l5, l6] {
        let (p, walks) = cursor_pull(&reader, root, l3, &held, &r.cursor);
        assert_eq!(walks, 1, "the cursor walk of {root}");
        let got = records(&p);
        for k in [
            key(kinds::ANSWER, answered),
            key(kinds::SIGNATURE, signed),
            key(kinds::CHECK_REQUEST, on_change),
            key(kinds::REVIEW, reviewed),
            key(kinds::CHECK_REQUEST, on_version),
            key(kinds::TAG, tag),
            key(kinds::ANSWER, tag_answer),
            key(kinds::DISPUTE, dispute),
            key(kinds::DISPUTE_RESOLUTION, resolution),
            key(kinds::PLAN, sealed),
        ] {
            assert!(got.contains(&k), "{k:?} travels with {root}");
        }
        assert!(!got.contains(&key(kinds::LANDING, l3)));
    }
    // the tip as root and base: the later attachments alone
    let (p, _) = cursor_pull(&reader, l3, l3, &held, &r.cursor);
    assert!(records(&p).contains(&key(kinds::ANSWER, answered)));
    assert!(!records(&p).contains(&key(kinds::LANDING, l4)));
    drop(reader);

    // the change pending before the pull lands after it: its landing and change travel
    let p = r.s.propose("late", "p", prov(Role::Writer)).unwrap();
    let l7 = r.s.land(&p, prov(Role::Approver)).unwrap();
    let late = r.s.landing(&l7).unwrap().changes[0];
    let reader = r.s.reader();
    let (p, _) = cursor_pull(&reader, l7, l3, &held, &r.cursor);
    assert!(records(&p).contains(&key(kinds::CHANGE, late)));

    // an interrupted pull keeps the older cursor: the cursor of the pull of the second
    // landing, with what that pull held, gives the full walk's batch too
    let (older, at2) = &r.older;
    let held2 = holdings(&reader, l2, *at2);
    for root in [l3, l6, l7] {
        let (p, walks) = cursor_pull(&reader, root, l2, &held2, older);
        assert_eq!(walks, 1, "the older cursor's walk of {root}");
        assert!(records(&p).contains(&key(kinds::LANDING, l3)));
    }
    let _ = &r.path;
}

#[test]
fn r6704_a_later_check_of_a_replayed_change_travels() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(&d.path().join("p")).unwrap();
    let l1 = land(&mut s, 1);
    warm(&mut s, l1);
    // change A in a view of its own, and B, its replay, in `work`
    let a = s
        .commit_to_view(
            "src",
            change_in(
                "src",
                vec![Op::Create {
                    block: block(50, "a claim"),
                }],
                None,
            ),
        )
        .unwrap();
    let mut b = change_in(
        "work",
        vec![Op::Create {
            block: block(50, "a claim"),
        }],
        None,
    );
    b.links.replayed_from = Some(a);
    let b = s.commit_to_view("work", b).unwrap();
    // P1 holds B; its next version P2 holds only C; P2 lands as L
    let p1 = s
        .propose_changes("work", "p", None, prov(Role::Writer), vec![b], None)
        .unwrap();
    let c = s
        .commit_to_view(
            "work",
            change_in(
                "work",
                vec![Op::Create {
                    block: block(51, "c claim"),
                }],
                None,
            ),
        )
        .unwrap();
    let p2 = s
        .propose_next(&p1, vec![c], "p", None, prov(Role::Writer), None)
        .unwrap();
    let l = s.land(&p2, prov(Role::Approver)).unwrap();
    let (cursor, at) = cursor_now(&s);
    let held = holdings(&s.reader(), l, at);
    // then a check request on A and its review. From the held tip, A is in the closure only
    // through the superseded version P1, which the scan cannot place: the one walk decides.
    // The next landing lands B again (view `work` still holds it): the cursor walk reaches A
    // through B's replay link. Both travel either way.
    let q = s
        .put(kinds::CHECK_REQUEST, &check_request(Some(a), None))
        .unwrap();
    let r = s.put(kinds::REVIEW, &check_review(q)).unwrap();
    let l2 = land(&mut s, 2);
    for (root, cursor_walks) in [(l, 0), (l2, 1)] {
        let (p, walks) = cursor_pull(&s.reader(), root, l, &held, &cursor);
        assert_eq!(walks, cursor_walks, "the walk of {root}");
        assert!(records(&p).contains(&key(kinds::CHECK_REQUEST, q)), "{p:?}");
        assert!(records(&p).contains(&key(kinds::REVIEW, r)), "{p:?}");
    }
    // a check request on the superseded version P1: no held landing names it, so the scan
    // cannot place it; the one walk decides, and it travels
    let q1 = s
        .put(kinds::CHECK_REQUEST, &check_request(None, Some(p1)))
        .unwrap();
    let l3 = land(&mut s, 3);
    for root in [l, l3] {
        let (p, walks) = cursor_pull(&s.reader(), root, l, &held, &cursor);
        assert_eq!(walks, 0, "the one walk decides");
        assert!(
            records(&p).contains(&key(kinds::CHECK_REQUEST, q1)),
            "{p:?}"
        );
        assert!(records(&p).contains(&key(kinds::CHECK_REQUEST, q)), "{p:?}");
    }
}

/// A project of two landings, the first with a claim and a figure: the receiver pulled the
/// second. Returns its cursor and the receiver's holdings.
struct Pulled {
    d: tempfile::TempDir,
    path: PathBuf,
    s: Store,
    ls: [Hash; 2],
    claim: Block,
    manifest: Hash,
    cursor: Vec<u8>,
    held: BTreeSet<ObjectKey>,
}

fn pulled() -> Pulled {
    pulled_warm(true)
}

/// `pulled()`, with the warm attachments of the second landing when `warmed`.
fn pulled_warm(warmed: bool) -> Pulled {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p");
    let mut s = Store::create(&path).unwrap();
    let manifest = s.put_blob(&b"figure bytes ".repeat(20)).unwrap();
    let claim = block(1, "claim one");
    let l1 = land_in(
        &mut s,
        "work",
        vec![
            Op::Create {
                block: claim.clone(),
            },
            Op::Create {
                block: figure(2, "a figure", manifest),
            },
        ],
        None,
    );
    let l2 = land(&mut s, 3);
    if warmed {
        warm(&mut s, l2);
    }
    let (cursor, at) = cursor_now(&s);
    let held = holdings(&s.reader(), l2, at);
    Pulled {
        d,
        path,
        s,
        ls: [l1, l2],
        claim,
        manifest,
        cursor,
        held,
    }
}

#[test]
fn r6704_each_late_attachment_after_the_cursor_travels() {
    // what targets a landing, a tag, a dispute or a proposal version, and a check of a change
    let Pulled {
        d: _d,
        mut s,
        ls: [l1, l2],
        cursor,
        held,
        ..
    } = pulled();
    let landing = s.landing(&l1).unwrap();
    let (c1, version) = (landing.changes[0], landing.proposal);
    let answered = s.put_answer(&answer(vec![l1])).unwrap();
    let signed = s.put_signature(&sig(l1, 1)).unwrap();
    let sealed = seal_plan(&mut s, l1, version);
    let dispute = s
        .put(
            kinds::DISPUTE,
            &dispute::Dispute {
                landing: l1,
                opened_by: prov(Role::Approver),
                reason: "wrong".into(),
                at_ms: 3,
            },
        )
        .unwrap();
    let resolution = s
        .put(
            kinds::DISPUTE_RESOLUTION,
            &dispute::DisputeResolution {
                dispute,
                outcome: dispute::DisputeOutcome::Withdrawn,
                by: prov(Role::Approver),
                correction: None,
            },
        )
        .unwrap();
    let on_change = s
        .put(kinds::CHECK_REQUEST, &check_request(Some(c1), None))
        .unwrap();
    let on_change_review = s.put(kinds::REVIEW, &check_review(on_change)).unwrap();
    let on_version = s
        .put(kinds::CHECK_REQUEST, &check_request(None, Some(version)))
        .unwrap();
    let on_version_review = s.put(kinds::REVIEW, &check_review(on_version)).unwrap();
    let tag = s
        .put_tag(&Tag {
            name: "v1".into(),
            landing: l1,
            message: None,
            tagged_by: prov(Role::Approver),
        })
        .unwrap();
    let l3 = land(&mut s, 4);
    let reader = s.reader();
    let ((p, walks), reads) =
        count_walk_reads_for_tests(|| cursor_pull(&reader, l3, l2, &held, &cursor));
    assert_eq!(walks, 1, "the cursor walk");
    let got = records(&p);
    for (what, k) in [
        ("answer", key(kinds::ANSWER, answered)),
        ("signature", key(kinds::SIGNATURE, signed)),
        ("sealed plan", key(kinds::PLAN, sealed)),
        ("dispute", key(kinds::DISPUTE, dispute)),
        ("resolution", key(kinds::DISPUTE_RESOLUTION, resolution)),
        (
            "check request of a change",
            key(kinds::CHECK_REQUEST, on_change),
        ),
        ("its review", key(kinds::REVIEW, on_change_review)),
        (
            "check request of a version",
            key(kinds::CHECK_REQUEST, on_version),
        ),
        ("its review", key(kinds::REVIEW, on_version_review)),
        ("tag", key(kinds::TAG, tag)),
    ] {
        assert!(got.contains(&k), "the {what} travels");
    }
    // the held landing's change stays home, named by the check request
    assert!(!got.contains(&key(kinds::CHANGE, c1)));
    assert!(p.history.prerequisites.contains(&key(kinds::CHANGE, c1)));
    // the walk stopped at the held landing: neither its proposal version nor the first
    // landing's is read (the cursor pull's reads include the full walk's, which reads both)
    let (_, cursor_reads) = count_walk_reads_for_tests(|| {
        prepared_history_closure_since(
            &reader,
            CANON,
            l3,
            &held,
            Some(l2),
            Some(&cursor),
            END_OF_LOG,
        )
        .unwrap()
    });
    assert_eq!(
        cursor_reads.get(&kinds::PROPOSAL),
        Some(&1),
        "{cursor_reads:?}"
    );
    assert!(reads[&kinds::PROPOSAL] > 1, "{reads:?}");
    drop(reader);
    drop(s);

    // removal requests and applies naming a block version, its change, a blob manifest and
    // its chunk: a removal apply after the end, so the walk is the full one, and they travel
    let Pulled {
        d: _d,
        path,
        s,
        ls: [_, l2],
        claim,
        manifest,
        cursor,
        held,
    } = pulled();
    drop(s);
    let fixture = authorized_batch_fixture(
        &path,
        &[
            RequestSpec::new(
                "work",
                vec![RedactTarget::Version {
                    id: claim.id.clone(),
                    version: claim.version_hash(),
                }],
            )
            .at(60),
            RequestSpec::new("work", vec![RedactTarget::Blob(manifest)]).at(61),
        ],
        &FixtureOptions::approved(Proof::local_human()),
    );
    let s = Store::open(&path).unwrap();
    let head = fixture.landing.unwrap();
    let (p, walks) = cursor_pull(&s.reader(), head, l2, &held, &cursor);
    assert_eq!(walks, 0, "a removal apply after the end walks in full");
    let got = records(&p);
    for r in &fixture.requests {
        assert!(got.contains(&key(kinds::REDACTION, r.request)));
    }
    for (apply, _) in &fixture.applies {
        assert!(got.contains(&key(kinds::REDACTION_APPLY, *apply)));
    }
    drop(s);

    // a carried span of a held change and its block, loaded into another store: the cursor
    // names another log, and the pull refuses as the full walk does
    let Pulled {
        d,
        path,
        s,
        ls: [l1, l2],
        claim,
        cursor,
        held,
        ..
    } = pulled_warm(false);
    let c = s.change(&s.landing(&l1).unwrap().changes[0]).unwrap();
    drop(s);
    let to = d.path().join("carried");
    {
        use carried_fixture::{block_residue, change_residue, find, framed_at, record, span};
        let frames = framed_at(&path);
        let residues = vec![block_residue(&claim), change_residue(&c)];
        let mut spans = vec![
            span(
                &find(&frames, kinds::BLOCK, claim.version_hash()),
                Some(&residues[0]),
                true,
            ),
            span(
                &find(&frames, kinds::CHANGE, c.id()),
                Some(&residues[1]),
                true,
            ),
        ];
        spans.sort_by_key(|s| s.place);
        let rec = record(
            vec![RedactTarget::Version {
                id: claim.id.clone(),
                version: claim.version_hash(),
            }],
            spans,
        );
        carried_fixture::load(&path, &to, &residues, std::slice::from_ref(&rec)).unwrap();
    }
    let s = Store::open(&to).unwrap();
    let reader = s.reader();
    let since = prepared_history_closure_since(
        &reader,
        CANON,
        l2,
        &held,
        Some(l1),
        Some(&cursor),
        END_OF_LOG,
    )
    .unwrap_err();
    let full = full_closure_for_test(&reader, CANON, l2, &held, Some(l1), END_OF_LOG).unwrap_err();
    assert_eq!((since.code, &since.message), (full.code, &full.message));
    assert_eq!(since.code, "E_REDACTED");
}

/// The canon batch of `root` less `base`'s closure, written.
fn batch(reader: &StoreReader, root: Hash, base: Option<Hash>) -> Vec<u8> {
    let p =
        prepared_history_closure_before(reader, CANON, root, &BTreeSet::new(), base, END_OF_LOG)
            .unwrap();
    let header = StreamHeader::canon_history(
        p.history.features,
        reader.repo_id().unwrap().unwrap(),
        root,
        p.history.prerequisites,
    );
    let mut source = StoreSource {
        reader,
        end: END_OF_LOG,
    };
    write_batch(&mut source, &header, &p.history.records, Vec::new())
        .unwrap()
        .0
}

/// The source takes the pushed batch `bytes` of canon landing `root`.
fn take(s: &mut Store, dir: &Path, bytes: &[u8], root: Hash) {
    let file = dir.join(format!("{root}.rdysync"));
    std::fs::write(&file, bytes).unwrap();
    s.take_fetched::<Infallible>(
        &[std::fs::File::open(&file).unwrap()],
        &FetchTarget {
            remote: "alice".into(),
            url: "https://127.0.0.1/r/demo".into(),
            purpose: CANON,
            root,
            view: None,
        },
        |_, _| Ok(()),
    )
    .unwrap();
}

#[test]
fn r6704_a_push_does_not_move_the_cursor() {
    // the source holds L1..L10 and took a push before (a batch it already held), and Alice
    // pulled L10: her cursor
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    let mut s = Store::create(&src).unwrap();
    let ls: Vec<Hash> = (1..=10).map(|n| land(&mut s, n)).collect();
    warm(&mut s, ls[0]);
    let again = batch(&s.reader(), ls[9], Some(ls[8]));
    take(&mut s, d.path(), &again, ls[9]);
    let (cursor, at) = cursor_now(&s);
    let mut held = holdings(&s.reader(), ls[9], at);
    drop(s);
    let alice = d.path().join("alice");
    carried_fixture::copy_store(&src, &alice);
    // Bob writes an answer that targets L5
    let mut s = Store::open(&src).unwrap();
    let bob = s.put_answer(&answer(vec![ls[4]])).unwrap();
    drop(s);
    // then Alice pushes L11: the source takes her batch, after Bob's answer
    let mut a = Store::open(&alice).unwrap();
    let l11 = land(&mut a, 11);
    let pushed = batch(&a.reader(), l11, Some(ls[9]));
    let mine = prepared_history_closure_before(
        &a.reader(),
        CANON,
        l11,
        &BTreeSet::new(),
        Some(ls[9]),
        END_OF_LOG,
    )
    .unwrap();
    held.extend(records(&mine));
    drop(a);
    let mut s = Store::open(&src).unwrap();
    take(&mut s, d.path(), &pushed, l11);
    // the source's canon moves to her tip, as a hub's does
    s.set_held(true).unwrap();
    s.move_project_canon(l11).unwrap();
    s.seal(vec![]).unwrap();
    s.set_held(false).unwrap();
    // her next pull, from her tip, with the cursor of her last pull: Bob's answer travels,
    // though the source took her push after it
    let (p, walks) = cursor_pull(&s.reader(), l11, l11, &held, &cursor);
    assert_eq!(walks, 1);
    assert!(records(&p).contains(&key(kinds::ANSWER, bob)));
    // a cursor of the source's end after her push would hide it: the push did not move hers
    let (after_push, _) = cursor_now(&s);
    let p = prepared_history_closure_since(
        &s.reader(),
        CANON,
        l11,
        &held,
        Some(l11),
        Some(&after_push),
        END_OF_LOG,
    )
    .unwrap();
    assert!(!records(&p).contains(&key(kinds::ANSWER, bob)));
    // a landing the source made itself on canon, pulled from her cursor
    let l12 = land(&mut s, 12);
    let (p, walks) = cursor_pull(&s.reader(), l12, l11, &held, &cursor);
    assert_eq!(walks, 1);
    assert!(records(&p).contains(&key(kinds::ANSWER, bob)));
    assert!(records(&p).contains(&key(kinds::LANDING, l12)));
    assert!(!records(&p).contains(&key(kinds::LANDING, ls[4])));
}

/// The pull of `root` above `base` with `cursor` gives the one walk's batch and reads what the
/// one walk reads, and takes no cursor walk.
fn walks_in_full(reader: &StoreReader, root: Hash, base: Hash, cursor: Option<&[u8]>, case: &str) {
    let none = BTreeSet::new();
    let ((since, walks), since_reads) = count_walk_reads_for_tests(|| {
        count_cursor_walks_for_tests(|| {
            prepared_history_closure_since(
                reader,
                CANON,
                root,
                &none,
                Some(base),
                cursor,
                END_OF_LOG,
            )
            .unwrap()
        })
    });
    let (one, one_reads) = count_walk_reads_for_tests(|| {
        prepared_history_closure_before(reader, CANON, root, &none, Some(base), END_OF_LOG).unwrap()
    });
    assert_eq!(walks, 0, "{case}: no cursor walk");
    assert_eq!(since, one, "{case}: the one walk's batch");
    assert_eq!(since_reads, one_reads, "{case}: the one walk's reads");
}

/// `pulled()`, then a later answer on the first landing and a third landing.
fn pulled_then_more() -> (Pulled, Hash) {
    let mut p = pulled();
    p.s.put_answer(&answer(vec![p.ls[0]])).unwrap();
    let l3 = land(&mut p.s, 4);
    (p, l3)
}

#[test]
fn r6704_each_refusal_walks_in_full() {
    let (p, l3) = pulled_then_more();
    let l2 = p.ls[1];
    let reader = p.s.reader();
    // the cursor itself is trusted: a cursor walk, and a batch smaller than the one walk's
    let (c, walks) = count_cursor_walks_for_tests(|| {
        prepared_history_closure_since(
            &reader,
            CANON,
            l3,
            &BTreeSet::new(),
            Some(l2),
            Some(&p.cursor),
            END_OF_LOG,
        )
        .unwrap()
    });
    assert_eq!(walks, 1);
    let one =
        prepared_history_closure_before(&reader, CANON, l3, &BTreeSet::new(), Some(l2), END_OF_LOG)
            .unwrap();
    assert!(c.history.records.len() < one.history.records.len());

    // no cursor, and malformed ones
    walks_in_full(&reader, l3, l2, None, "no cursor");
    walks_in_full(&reader, l3, l2, Some(b"junk"), "a malformed cursor");
    walks_in_full(&reader, l3, l2, Some(&[]), "an empty cursor");
    walks_in_full(
        &reader,
        l3,
        l2,
        Some(&p.cursor[..p.cursor.len() - 1]),
        "a cut cursor",
    );
    let parsed = PullCursor::decode(&p.cursor).unwrap();
    assert_eq!(PullCursor::decode(&parsed.encode()), Some(parsed));
    // another repo
    let other = PullCursor {
        repo: RepoId([7; 16]),
        ..parsed
    };
    walks_in_full(&reader, l3, l2, Some(&other.encode()), "another repo");
    // another FORMAT digest (a store upgrade)
    let upgraded = PullCursor {
        format: Hash([8; 32]),
        ..parsed
    };
    walks_in_full(&reader, l3, l2, Some(&upgraded.encode()), "another FORMAT");
    // an end inside a frame
    for offset in [parsed.end.offset - 1, parsed.end.offset + 1, 1] {
        let inside = PullCursor {
            end: Location {
                segment: parsed.end.segment,
                offset,
            },
            ..parsed
        };
        walks_in_full(
            &reader,
            l3,
            l2,
            Some(&inside.encode()),
            "an end inside a frame",
        );
    }
    // an end past the sealed log
    let end = p.s.log_end();
    for past in [
        Location {
            segment: end.segment,
            offset: end.offset + 64,
        },
        Location {
            segment: end.segment + 1,
            offset: 0,
        },
    ] {
        let past = PullCursor {
            end: past,
            ..parsed
        };
        walks_in_full(&reader, l3, l2, Some(&past.encode()), "an end past the log");
    }
    // the hash of another frame before the end
    let changed = PullCursor {
        frame: Hash([9; 32]),
        ..parsed
    };
    walks_in_full(&reader, l3, l2, Some(&changed.encode()), "a changed hash");
    drop(reader);
    drop(p.s);

    // another store under the same repo: a copy that wrote other frames of the same size
    // before the end (a load of another dump, or a restore from another backup)
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p");
    let mut s = Store::create(&path).unwrap();
    let l1 = land(&mut s, 1);
    let l2 = land(&mut s, 2);
    drop(s);
    let twin = d.path().join("twin");
    carried_fixture::copy_store(&path, &twin);
    let mut s = Store::open(&path).unwrap();
    s.put_answer(&answer(vec![l1])).unwrap();
    let (cursor, at) = cursor_now(&s);
    drop(s);
    let mut t = Store::open(&twin).unwrap();
    t.put_answer(&answer(vec![l2])).unwrap();
    assert_eq!(t.log_end(), at, "the same layout");
    let l3 = land(&mut t, 3);
    walks_in_full(
        &t.reader(),
        l3,
        l2,
        Some(&cursor),
        "another log under the same end",
    );
    drop(t);

    // a force move after the end: canon leaves its chain, and the old tip is marked replaced
    let (mut p, l3) = pulled_then_more();
    let (l1, l2) = (p.ls[0], p.ls[1]);
    let mark = Replaced {
        kind: ReplacedKind::Landing,
        by: l1,
        at_ms: 1,
    };
    let refs = |name: String, value: Vec<u8>| {
        (
            kinds::REF_UPDATE,
            enc(&kinds::RefUpdate {
                name,
                value,
                at: Location {
                    segment: 0,
                    offset: 0,
                },
            }),
        )
    };
    write_held(
        &mut p.s,
        vec![
            refs("canon".into(), l1.0.to_vec()),
            refs(replaced_ref(&l3), mark.encode()),
        ],
    );
    walks_in_full(&p.s.reader(), l3, l2, Some(&p.cursor), "a force move");
    // and a canon ref moved off its chain with no mark
    let (mut p, l3) = pulled_then_more();
    let l1 = p.ls[0];
    let l2 = p.ls[1];
    write_held(&mut p.s, vec![refs("canon".into(), l1.0.to_vec())]);
    let l4 = land(&mut p.s, 5);
    walks_in_full(
        &p.s.reader(),
        l4,
        l2,
        Some(&p.cursor),
        "canon off its chain",
    );
    let _ = l3;

    // a removal apply after the end (a history removal)
    let Pulled {
        d: _d,
        path,
        s,
        ls: [_, l2],
        claim,
        cursor,
        ..
    } = pulled();
    drop(s);
    let fixture = authorized_batch_fixture(
        &path,
        &[RequestSpec::new(
            "work",
            vec![RedactTarget::Version {
                id: claim.id.clone(),
                version: claim.version_hash(),
            }],
        )
        .at(60)],
        &FixtureOptions::approved(Proof::local_human()),
    );
    let s = Store::open(&path).unwrap();
    walks_in_full(
        &s.reader(),
        fixture.landing.unwrap(),
        l2,
        Some(&cursor),
        "a removal apply",
    );
}

/// Lands a block whose body is `n` repeated over `len` bytes.
fn land_long(s: &mut Store, id: u32, n: u8, len: usize) -> Hash {
    let body: String = (0..len)
        .map(|i| char::from(b'a' + ((i * 7 + usize::from(n)) % 26) as u8))
        .collect();
    land_in(
        s,
        "work",
        vec![Op::Create {
            block: block(id, &body),
        }],
        None,
    )
}

#[test]
fn r6704_a_compaction_keeps_the_cursor() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p");
    let mut s = Store::create(&path).unwrap();
    land_long(&mut s, 1, 0, 20_000);
    let l2 = land(&mut s, 2);
    let (cursor, at) = cursor_now(&s);
    let held = holdings(&s.reader(), l2, at);
    // the same long text again, then a later answer of a held landing, then a compaction
    land_long(&mut s, 3, 0, 20_000);
    let answered = s.put_answer(&answer(vec![l2])).unwrap();
    let l4 = land(&mut s, 4);
    s.compact(false).unwrap();
    drop(s);
    let s = Store::open(&path).unwrap();
    let (p, walks) = cursor_pull(&s.reader(), l4, l2, &held, &cursor);
    assert_eq!(walks, 1, "the cursor walk after a compaction");
    assert!(records(&p).contains(&key(kinds::ANSWER, answered)));
    assert!(records(&p).contains(&key(kinds::LANDING, l4)));
}
