//! r6604 (D-5Y276, D-KE83X, D-FNRXT): a pull's closure in one walk that skips held payload.
//!
//! The batch does not change: every pull gives the same records, prerequisites and features as
//! the full walk (the base's link closure, then a walk from the root through every held key).
//! An attachment written after a pull to a held record travels with the next pull, a push by
//! the receiver hides none, and the payload of a held landing is not read.
use crate::carried_fixture;
use crate::redaction_fixture;

use rdy_model::assessment::*;
use rdy_model::plan::{Plan, PlanSeal};
use rdy_model::redaction::RedactTarget;
use rdy_model::signature::Signature;
use rdy_model::*;
use rdy_store::closure::{
    END_OF_LOG, PreparedClosure, StoreSource, count_walk_reads_for_tests, full_closure_for_test,
    prepared_history_closure_before, with_full_walk_oracle_for_tests, write_batch,
};
use rdy_store::kinds;
use rdy_store::object_refs::ObjectKey;
use rdy_store::sync_stream::{StreamHeader, StreamPurpose};
use rdy_store::take_batch::FetchTarget;
use rdy_store::{LandRequest, Store, StoreReader};
use redaction_fixture::{FixtureOptions, Proof, RequestSpec, authorized_batch_fixture, enc};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::path::PathBuf;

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

fn change(ops: Vec<Op>, intent: Option<Hash>) -> Change {
    Change {
        view: "work".into(),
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

/// Commits `ops` to the view `work`, proposes and lands it. Returns the landing.
fn land_ops(s: &mut Store, ops: Vec<Op>, intent: Option<Hash>) -> Hash {
    s.commit_to_view("work", change(ops, intent)).unwrap();
    let p = s.propose("work", "p", prov(Role::Writer)).unwrap();
    s.land(&p, prov(Role::Approver)).unwrap()
}

/// Lands one change that creates block `n`.
fn land(s: &mut Store, n: u32) -> Hash {
    land_ops(
        s,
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

/// The PLAN frame of `p` and its `plan/<view>` ref, as the plan writers compose them.
fn plan_frames(p: &Plan) -> Vec<(u8, Vec<u8>)> {
    vec![
        rdy_store::codec::item_new(kinds::PLAN, p),
        (
            kinds::REF_UPDATE,
            enc(&kinds::RefUpdate {
                name: format!("plan/{}", p.view),
                value: p.id().0.to_vec(),
                at: rdy_store::segment::Location {
                    segment: 0,
                    offset: 0,
                },
            }),
        ),
    ]
}

/// The pull of `root` less `known` and `base`'s link closure, by the one walk, after checking
/// that the full walk gives the same batch (or the same refusal).
fn pull(
    reader: &StoreReader,
    purpose: StreamPurpose,
    root: Hash,
    base: Option<Hash>,
    known: &BTreeSet<ObjectKey>,
) -> Result<PreparedClosure, (&'static str, String)> {
    let one = prepared_history_closure_before(reader, purpose, root, known, base, END_OF_LOG)
        .map_err(|e| (e.code, e.message));
    let full = full_closure_for_test(reader, purpose, root, known, base, END_OF_LOG)
        .map_err(|e| (e.code, e.message));
    assert_eq!(one, full, "root {root} base {base:?}");
    one
}

fn records(p: &PreparedClosure) -> BTreeSet<ObjectKey> {
    p.history.records.iter().copied().collect()
}

/// A project of five landings around a figure with a blob and an intent: the first lands a
/// claim and the figure, the third updates the claim (its base is held payload), the fourth
/// updates the figure's caption and keeps its blob, the fifth names the intent again. Later
/// attachments of the first landing follow, and a view `draft` forks from the second.
fn rich_history() -> (tempfile::TempDir, PathBuf, [Hash; 5], Vec<Hash>) {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p");
    let mut s = Store::create(&path).unwrap();
    let i = s.put(kinds::INTENT, &intent("write the claims")).unwrap();
    let manifest = s.put_blob(&b"figure bytes ".repeat(20)).unwrap();
    let claim = block(1, "claim one");
    let fig = figure(2, "a figure", manifest);
    let l1 = land_ops(
        &mut s,
        vec![
            Op::Create {
                block: claim.clone(),
            },
            Op::Create { block: fig.clone() },
        ],
        Some(i),
    );
    let l2 = land(&mut s, 3);
    let l3 = land_ops(
        &mut s,
        vec![Op::Update {
            base: claim.version_hash(),
            block: block(1, "claim one, again"),
        }],
        None,
    );
    let l4 = land_ops(
        &mut s,
        vec![Op::Update {
            base: fig.version_hash(),
            block: figure(2, "a figure, recaptioned", manifest),
        }],
        None,
    );
    let l5 = land_ops(
        &mut s,
        vec![Op::Create {
            block: block(4, "claim four"),
        }],
        Some(i),
    );
    // late attachments of the first landing and of its change
    let c1 = s.landing(&l1).unwrap().changes[0];
    s.put_answer(&answer(vec![l1])).unwrap();
    s.put_signature(&sig(l1, 1)).unwrap();
    s.put(kinds::CHECK_REQUEST, &check_request(Some(c1), None))
        .unwrap();
    s.put_tag(&Tag {
        name: "v1".into(),
        landing: l1,
        message: None,
        tagged_by: prov(Role::Approver),
    })
    .unwrap();
    // a view forked from the second landing, with two commits
    s.view_create("draft", Some(l2), None, false, &prov(Role::Writer))
        .unwrap();
    let mut c = change(
        vec![Op::Create {
            block: block(9, "draft"),
        }],
        Some(i),
    );
    c.view = "draft".into();
    s.commit_to_view("draft", c).unwrap();
    let mut c = change(
        vec![Op::Create {
            block: block(10, "draft two"),
        }],
        None,
    );
    c.view = "draft".into();
    s.commit_to_view("draft", c).unwrap();
    let mut ops = vec![];
    let mut at = Some(s.view_head("draft").unwrap().unwrap().head);
    while let Some(h) = at {
        ops.push(h);
        at = s.view_op(&h).unwrap().prev;
    }
    drop(s);
    (d, path, [l1, l2, l3, l4, l5], ops)
}

#[test]
fn r6604_one_walk_equals_the_full_walk() {
    let (_d, path, ls, ops) = rich_history();
    let s = Store::open(&path).unwrap();
    let reader = s.reader();
    let none = BTreeSet::new();
    with_full_walk_oracle_for_tests(|| {
        // every root and base of the canon chain, with nothing known, and with the base's
        // first landing known
        for (j, root) in ls.iter().enumerate() {
            pull(&reader, CANON, *root, None, &none).unwrap();
            for base in &ls[..=j] {
                pull(&reader, CANON, *root, Some(*base), &none).unwrap();
                let known = BTreeSet::from([key(kinds::LANDING, ls[0])]);
                pull(&reader, CANON, *root, Some(*base), &known).unwrap();
            }
            // a base above the root: the root's closure is held
            if j + 1 < ls.len() {
                pull(&reader, CANON, *root, Some(ls[j + 1]), &none).unwrap();
            }
            // the oracle switch runs the full walk too, and requires the same batch
            prepared_history_closure_before(&reader, CANON, *root, &none, Some(ls[0]), END_OF_LOG)
                .unwrap();
        }
        // a view history, every op as root and base
        for (j, root) in ops.iter().enumerate() {
            pull(&reader, StreamPurpose::ViewHistory, *root, None, &none).unwrap();
            for base in &ops[j..] {
                pull(
                    &reader,
                    StreamPurpose::ViewHistory,
                    *root,
                    Some(*base),
                    &none,
                )
                .unwrap();
            }
        }
        // a base the store does not hold, and a root it does not hold
        assert_eq!(
            pull(&reader, CANON, ls[4], Some(Hash([5; 32])), &none)
                .unwrap_err()
                .0,
            "E_UNRESOLVED_REF"
        );
        assert_eq!(
            pull(&reader, CANON, Hash([5; 32]), Some(ls[0]), &none)
                .unwrap_err()
                .0,
            "E_UNRESOLVED_REF"
        );
    });
    // the held claim version that the third landing updates is a prerequisite, not a record
    let p = pull(&reader, CANON, ls[2], Some(ls[1]), &none).unwrap();
    let claim = block(1, "claim one").version_hash();
    assert!(!records(&p).contains(&key(kinds::BLOCK, claim)));
    let refs: BTreeSet<ObjectKey> = p.records.iter().flat_map(|r| r.refs.clone()).collect();
    assert!(refs.contains(&key(kinds::BLOCK, claim)));
}

/// A project of two landings, the first with a claim and a figure: the receiver pulled the
/// second.
fn pulled() -> (tempfile::TempDir, PathBuf, Store, [Hash; 2], Block, Hash) {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p");
    let mut s = Store::create(&path).unwrap();
    let manifest = s.put_blob(&b"figure bytes ".repeat(20)).unwrap();
    let claim = block(1, "claim one");
    let l1 = land_ops(
        &mut s,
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
    let none = BTreeSet::new();
    pull(&s.reader(), CANON, l2, None, &none).unwrap();
    (d, path, s, [l1, l2], claim, manifest)
}

#[test]
fn r6604_each_late_attachment_travels() {
    let none = BTreeSet::new();
    // what targets a landing, a tag, a dispute or a proposal version, and a check of a change
    let (_d, _p, mut s, [l1, l2], _, _) = pulled();
    let landing = s.landing(&l1).unwrap();
    let (c1, version) = (landing.changes[0], landing.proposal);
    let answered = s.put_answer(&answer(vec![l1])).unwrap();
    let signed = s.put_signature(&sig(l1, 1)).unwrap();
    let sealed = Plan {
        stable: None,
        prev: None,
        view: "work".into(),
        proposal: Some(version),
        answers: vec![],
        heads: vec![],
        provenance: prov(Role::Writer),
        seal: Some(PlanSeal {
            landing: l1,
            version,
            decisions: vec![],
            items: vec![],
        }),
        read_identity: None,
    };
    s.set_held(true).unwrap();
    s.write_guarded_for_tests(plan_frames(&sealed)).unwrap();
    s.seal(vec![]).unwrap();
    s.set_held(false).unwrap();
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
    let (_, reads) = count_walk_reads_for_tests(|| {
        prepared_history_closure_before(&reader, CANON, l3, &none, Some(l2), END_OF_LOG).unwrap()
    });
    let p = pull(&reader, CANON, l3, Some(l2), &none).unwrap();
    let got = records(&p);
    for (what, k) in [
        ("answer", key(kinds::ANSWER, answered)),
        ("signature", key(kinds::SIGNATURE, signed)),
        ("sealed plan", key(kinds::PLAN, sealed.id())),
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
    // and the held payload was not read: the new landing's one change only
    assert_eq!(reads.get(&kinds::CHANGE), Some(&1));
    drop(reader);
    drop(s);

    // removal requests and applies naming a block version, its change, a blob manifest and
    // its chunk
    let (_d, path, s, [_, l2], claim, manifest) = pulled();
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
    let mut named: BTreeSet<u8> = BTreeSet::new();
    for r in &fixture.requests {
        let m = &r.draft.request.manifest;
        named.extend(m.spans.iter().map(|s| s.kind));
        if !m.blobs.is_empty() {
            named.insert(kinds::BLOB_MANIFEST);
        }
    }
    for kind in [
        kinds::BLOCK,
        kinds::CHANGE,
        kinds::BLOB_MANIFEST,
        kinds::BLOB_CHUNK,
    ] {
        assert!(named.contains(&kind), "a removal names kind {kind}");
    }
    let head = fixture.landing.unwrap();
    let p = pull(&s.reader(), CANON, head, Some(l2), &none).unwrap();
    let got = records(&p);
    for r in &fixture.requests {
        assert!(got.contains(&key(kinds::REDACTION, r.request)));
    }
    for (apply, _) in &fixture.applies {
        assert!(got.contains(&key(kinds::REDACTION_APPLY, *apply)));
    }
    drop(s);

    // a carried span of a held change and its block: the next pull refuses as the full walk
    let (d, path, s, [l1, l2], claim, _) = pulled();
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
    let e = pull(&s.reader(), CANON, l2, Some(l1), &none).unwrap_err();
    assert_eq!(e.0, "E_REDACTED");
}

/// The canon batch of `root` less `base`'s closure, written.
fn batch(reader: &StoreReader, root: Hash, base: Option<Hash>) -> Vec<u8> {
    let p = pull(reader, CANON, root, base, &BTreeSet::new()).unwrap();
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

#[test]
fn r6604_a_push_does_not_hide_an_attachment() {
    // the source holds L1..L10, and Alice pulled L10
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    let mut s = Store::create(&src).unwrap();
    let ls: Vec<Hash> = (1..=10).map(|n| land(&mut s, n)).collect();
    pull(&s.reader(), CANON, ls[9], None, &BTreeSet::new()).unwrap();
    drop(s);
    let alice = d.path().join("alice");
    carried_fixture::copy_store(&src, &alice);
    // Bob writes an answer that targets L5
    let mut s = Store::open(&src).unwrap();
    let bob = s.put_answer(&answer(vec![ls[4]])).unwrap();
    drop(s);
    // then Alice pushes L11: the source takes her batch
    let mut a = Store::open(&alice).unwrap();
    let l11 = land(&mut a, 11);
    let pushed = batch(&a.reader(), l11, Some(ls[9]));
    drop(a);
    let file = d.path().join("l11.rdysync");
    std::fs::write(&file, &pushed).unwrap();
    let mut s = Store::open(&src).unwrap();
    s.take_fetched::<Infallible>(
        &[std::fs::File::open(&file).unwrap()],
        &FetchTarget {
            remote: "alice".into(),
            url: "https://127.0.0.1/r/demo".into(),
            purpose: CANON,
            root: l11,
            view: None,
        },
        |_, _| Ok(()),
    )
    .unwrap();
    // her next pull, from her tip, carries Bob's answer
    let p = pull(&s.reader(), CANON, l11, Some(l11), &BTreeSet::new()).unwrap();
    assert!(records(&p).contains(&key(kinds::ANSWER, bob)));
    // and so does a pull of a landing the source made itself on canon
    let l12 = land(&mut s, 12);
    let p = pull(&s.reader(), CANON, l12, Some(ls[9]), &BTreeSet::new()).unwrap();
    assert!(records(&p).contains(&key(kinds::ANSWER, bob)));
    assert!(!records(&p).contains(&key(kinds::LANDING, ls[4])));
}

fn scores(n: u32) -> AssessmentScores {
    AssessmentScores {
        overall: n,
        grounded: n,
        consistent: n,
        current: n,
        connected: n,
        complete: n,
        governed: n,
    }
}

/// An assessment of version `proposal` on canon `base`, as the engine's landing carries one.
fn assessment(proposal: Hash, base: Option<Hash>) -> Assessment {
    Assessment {
        proposal,
        base,
        method: 1,
        pack: AssessmentPack {
            name: "rdy-qa".into(),
            version: "1.0.0".into(),
            digest: Hash::of(b"pack digest"),
        },
        config: Hash::of(b"config"),
        policy: None,
        facts: AssessmentFacts {
            changes: 1,
            consequences: 0,
            plan: AssessmentPlanCounts {
                open: 0,
                closed: 0,
                deferred: 0,
                by_kind: vec![],
            },
            supersedes: vec![],
            reaffirms: vec![],
            reversibility: vec![],
            exceptions: vec![],
        },
        tensions: vec![],
        tensions_omitted: 0,
        suspects: vec![],
        suspects_omitted: 0,
        coverage: AssessmentCoverage {
            pages: vec![],
            corpus: AssessmentScoreChange {
                before: scores(50),
                after: scores(60),
            },
        },
        confidence: AssessmentConfidence {
            level: AssessmentLevel::High,
            reasons: vec![],
        },
        reach: vec![],
        card: AssessmentCard {
            hash: Hash::of(b"card"),
            facts: vec!["Changes: 1".into()],
        },
        scope: AssessmentScope {
            proposal,
            blocks: vec![],
        },
        issues: vec![],
    }
}

/// Lands one change that creates block `n`, with an assessment of its version on canon `tip`,
/// as the engine lands.
fn land_assessed(s: &mut Store, n: u32, tip: Option<Hash>) -> Hash {
    s.commit_to_view(
        "work",
        change(
            vec![Op::Create {
                block: block(n, &format!("claim {n}")),
            }],
            None,
        ),
    )
    .unwrap();
    let p = s.propose("work", "p", prov(Role::Writer)).unwrap();
    let a = s.put_assessment(&assessment(p, tip)).unwrap();
    s.land_atomic(LandRequest {
        proposal: p,
        accept: None,
        approver: prov(Role::Approver),
        alt: None,
        relay: None,
        evidence: None,
        assessment: Some(a),
    })
    .unwrap()
    .landing
}

/// The record reads by kind of a pull of one new landing (no payload-naming attachment) on a
/// project of `n` landings, each with an assessment when `assessed`.
fn reads_of_one_landing_pull(n: u32, assessed: bool) -> BTreeMap<u8, u64> {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(&d.path().join("p")).unwrap();
    let land_one = |s: &mut Store, i: u32, tip: Option<Hash>| {
        if assessed {
            land_assessed(s, i, tip)
        } else {
            land(s, i)
        }
    };
    let mut tip = land_one(&mut s, 1, None);
    for i in 2..=n {
        tip = land_one(&mut s, i, Some(tip));
    }
    let new = land_one(&mut s, n + 1, Some(tip));
    let reader = s.reader();
    let none = BTreeSet::new();
    let (p, reads) = count_walk_reads_for_tests(|| {
        prepared_history_closure_before(&reader, CANON, new, &none, Some(tip), END_OF_LOG).unwrap()
    });
    // the same batch as the full walk
    assert_eq!(
        p,
        full_closure_for_test(&reader, CANON, new, &none, Some(tip), END_OF_LOG).unwrap()
    );
    assert!(records(&p).contains(&key(kinds::LANDING, new)));
    assert!(!records(&p).contains(&key(kinds::LANDING, tip)));
    reads
}

#[test]
fn r6604_held_payload_is_not_read() {
    let payload = [
        kinds::SNAPSHOT,
        kinds::SNAPSHOT_DELTA,
        kinds::CHANGE,
        kinds::BLOCK,
        kinds::PLAN,
        kinds::ASSESSMENT,
        kinds::BLOB_MANIFEST,
        kinds::BLOB_CHUNK,
    ];
    let of = |reads: &BTreeMap<u8, u64>, kinds: &[u8]| -> BTreeMap<u8, u64> {
        reads
            .iter()
            .filter(|(k, _)| kinds.contains(k))
            .map(|(k, n)| (*k, *n))
            .collect()
    };
    let small = reads_of_one_landing_pull(10, false);
    let large = reads_of_one_landing_pull(1_000, false);
    assert_eq!(
        of(&small, &payload),
        of(&large, &payload),
        "{small:?} and {large:?}"
    );
    // the new landing's change and its block: read once each
    assert_eq!(of(&small, &payload).get(&kinds::CHANGE), Some(&1));
    assert_eq!(of(&small, &payload).get(&kinds::BLOCK), Some(&1));
    // the landing spine is walked
    assert!(large[&kinds::LANDING] > small[&kinds::LANDING]);

    // landings that each carry an assessment, as the engine's landing does: the payload is not
    // read; an assessment and a plan are, at most one each per held landing of the spine and
    // the new landing's, since they place proposals and their attachments
    let held_payload = [
        kinds::SNAPSHOT,
        kinds::SNAPSHOT_DELTA,
        kinds::CHANGE,
        kinds::BLOCK,
        kinds::BLOB_MANIFEST,
        kinds::BLOB_CHUNK,
    ];
    let small = reads_of_one_landing_pull(10, true);
    let large = reads_of_one_landing_pull(1_000, true);
    assert_eq!(
        of(&small, &held_payload),
        of(&large, &held_payload),
        "{small:?} and {large:?}"
    );
    assert_eq!(of(&small, &held_payload).get(&kinds::CHANGE), Some(&1));
    assert_eq!(of(&small, &held_payload).get(&kinds::BLOCK), Some(&1));
    for (n, reads) in [(10u64, &small), (1_000, &large)] {
        for kind in [kinds::ASSESSMENT, kinds::PLAN] {
            let read = reads.get(&kind).copied().unwrap_or(0);
            assert!(read <= n + 1, "{n} landings: {reads:?}");
        }
    }
    assert!(small[&kinds::ASSESSMENT] > 1, "{small:?}");
}

#[test]
fn r6604_superseded_replay_keeps_late_check() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(&d.path().join("p")).unwrap();
    land(&mut s, 1);
    // change A in a view of its own, and B, its replay, in `work`
    let mut a = change(
        vec![Op::Create {
            block: block(50, "a claim"),
        }],
        None,
    );
    a.view = "src".into();
    let a = s.commit_to_view("src", a).unwrap();
    let mut b = change(
        vec![Op::Create {
            block: block(50, "a claim"),
        }],
        None,
    );
    b.links.replayed_from = Some(a);
    let b = s.commit_to_view("work", b).unwrap();
    // P1 holds B; its next version P2 holds only C, independent of B; P2 lands as L
    let p1 = s
        .propose_changes("work", "p", None, prov(Role::Writer), vec![b], None)
        .unwrap();
    let c = s
        .commit_to_view(
            "work",
            change(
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
    let none = BTreeSet::new();
    pull(&s.reader(), CANON, l, None, &none).unwrap();
    // then a check request on A, and its review
    let q = s
        .put(kinds::CHECK_REQUEST, &check_request(Some(a), None))
        .unwrap();
    let r = s.put(kinds::REVIEW, &check_review(q)).unwrap();
    // the next pull, from the tip, carries both, as the full walk does
    let p = pull(&s.reader(), CANON, l, Some(l), &none).unwrap();
    assert!(records(&p).contains(&key(kinds::CHECK_REQUEST, q)), "{p:?}");
    assert!(records(&p).contains(&key(kinds::REVIEW, r)), "{p:?}");
}
