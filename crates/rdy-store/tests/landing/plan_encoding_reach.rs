//! How far PLAN encoding 1 reaches (D-NS20R, the `neighbor_plan` rule): every PLAN 2 that the
//! frozen store fixtures and a generated project with neighbor confirms hold is re-encoded as a
//! whole PLAN 1 and held to what a PLAN 1 may say. No production writer is involved.
use rdy_model::encoding::{PLAN_DELTA_ENCODING, PLAN_NEIGHBOR_ENCODING, encoded_hash};
use rdy_model::plan::{
    NEIGHBOR_EDGE, Plan, PlanAct, PlanAnswer, PlanHead, PlanKind, PlanOutcome, PlanSeal,
    SealedItem, item_hash, outcome_allowed_in,
};
use rdy_model::plan_encoding::full_body;
use rdy_model::*;
use rdy_store::codec::{self, VERSIONED};
use rdy_store::kinds::{self, RefUpdate};
use rdy_store::plan::plan_ref;
use rdy_store::plan_record::{self, PlanRecord};
use rdy_store::redaction::StoredFrame;
use rdy_store::segment::Location;
use rdy_store::{Store, StoreError};
use std::collections::BTreeMap;
use std::path::Path;

fn prov(actor: &str, role: Role) -> Provenance {
    Provenance {
        actor: actor.into(),
        run: None,
        role,
        at_ms: 3,
    }
}

fn writer() -> Provenance {
    prov("agent:w", Role::Writer)
}

fn human() -> Provenance {
    prov("human:alice", Role::Approver)
}

fn id(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

/// A store at `path` with one claim in view `work`.
fn store(path: &Path) -> Store {
    let mut s = Store::create(path).unwrap();
    s.commit_to_view(
        "work",
        Change {
            view: "work".into(),
            ops: vec![Op::Create {
                block: Block {
                    id: id("b-00001"),
                    block_type: "claim".into(),
                    parent: None,
                    order: "V".into(),
                    fields: BTreeMap::new(),
                    body: "the subject claim".into(),
                    links: BTreeMap::new(),
                    pins: BTreeMap::new(),
                    foreign: Default::default(),
                    read_identity: None,
                },
            }],
            deps: vec![],
            provenance: writer(),
            justification: None,
            message: String::new(),
            links: ChangeLinks::default(),
            read_identity: None,
        },
    )
    .unwrap();
    s
}

fn item(cause: &str, kind: PlanKind, outcome: PlanOutcome) -> SealedItem {
    let cause = id(cause);
    SealedItem {
        id: item_hash(&cause, "b-00001", kind),
        kind,
        subject: "b-00001".into(),
        cause,
        edge: NEIGHBOR_EDGE.into(),
        outcome,
        answer: None,
    }
}

/// A grouped neighbor confirm of two causes (one evidence digest on both cells) and a confirmed
/// neighbor update, sorted by item id.
fn neighbor_items() -> Vec<SealedItem> {
    let mut items = vec![
        item("b-00002", PlanKind::Confirm, PlanOutcome::Confirmed),
        item("b-00003", PlanKind::Confirm, PlanOutcome::Confirmed),
        item("b-00004", PlanKind::Update, PlanOutcome::Confirmed),
    ];
    items.sort_by_key(|i| i.id);
    items
}

/// A project the writer made: answer-only versions that confirm a neighbor item cell by cell
/// with one evidence digest, a proposal that binds the first, and the landing that seals
/// [`neighbor_items`] after the later ones.
fn generated(path: &Path) -> Store {
    let mut s = store(path);
    let evidence = Hash::of(b"the whole cause set");
    let mut answers: Vec<PlanAnswer> = neighbor_items()
        .iter()
        .map(|i| PlanAnswer {
            item: i.id,
            act: PlanAct::Confirm,
            reason: Some("the neighbor still holds".into()),
            subject: Some(Hash::of(b"the subject content")),
            cause: evidence,
            by: writer(),
        })
        .collect();
    answers.sort_by_key(|a| a.item);
    let bound = Plan {
        stable: None,
        prev: None,
        view: "work".into(),
        proposal: None,
        answers: answers[..2].to_vec(),
        heads: vec![PlanHead {
            repo: "app".into(),
            head: Some("a".repeat(40)),
        }],
        provenance: writer(),
        seal: None,
        read_identity: None,
    };
    let first = s.put_plan(&bound).unwrap();
    let second = s
        .put_plan(&Plan {
            stable: Some(first),
            prev: Some(first),
            answers: answers.clone(),
            ..bound.clone()
        })
        .unwrap();
    s.set_held(true).unwrap();
    let proposal = s.propose("work", "first", writer()).unwrap();
    let proposed = Plan {
        stable: Some(first),
        prev: Some(second),
        proposal: Some(proposal),
        answers: answers.clone(),
        ..bound.clone()
    };
    let frame = s.select_plan_frame(&proposed, &[]).unwrap();
    let at = frame.hash();
    s.write_guarded_for_tests(vec![frame.into_item(), ref_frame(at)])
        .unwrap();
    s.seal(vec![]).unwrap();
    s.set_held(false).unwrap();
    let mut prepared = s
        .prepare_land(rdy_store::LandRequest {
            proposal,
            accept: None,
            approver: human(),
            alt: None,
            relay: None,
            evidence: None,
            assessment: None,
        })
        .unwrap();
    let seal = Plan {
        prev: Some(at),
        proposal: Some(prepared.landed_version()),
        provenance: human(),
        seal: Some(PlanSeal {
            landing: prepared.hash(),
            version: prepared.landed_version(),
            decisions: vec![],
            items: neighbor_items(),
        }),
        ..proposed
    };
    s.plan_landing(&mut prepared, None, Some(&seal)).unwrap();
    s.commit_land(prepared, &[]).unwrap();
    s.check_objects().unwrap();
    s
}

fn ref_frame(plan: Hash) -> (u8, Vec<u8>) {
    let update = RefUpdate {
        name: plan_ref("work"),
        value: plan.0.to_vec(),
        at: Location {
            segment: 0,
            offset: 0,
        },
    };
    (kinds::REF_UPDATE, postcard::to_allocvec(&update).unwrap())
}

/// The PLAN 2 versions of `s`, hydrated, in log order, and how many of their frames are deltas.
fn plans_of_encoding_two(s: &Store) -> (Vec<(Hash, Plan)>, usize) {
    let mut found = vec![];
    let origin = Location {
        segment: 0,
        offset: 0,
    };
    s.reader()
        .for_each_record_from(origin, s.log_end(), |_, frame, _| {
            if let StoredFrame::Present {
                kind,
                hash,
                payload,
            } = frame
                && kind & !VERSIONED == kinds::PLAN
            {
                let o = codec::split(kind, payload).unwrap();
                if o.version == PLAN_NEIGHBOR_ENCODING {
                    found.push(hash);
                }
            }
            Ok(())
        })
        .unwrap();
    let mut deltas = 0;
    let plans = found
        .into_iter()
        .map(|h| {
            let (version, body) = s.get_versioned_body(kinds::PLAN, &h).unwrap();
            let (record, _) = plan_record::decode_body(version, &body).unwrap();
            deltas += usize::from(matches!(record, PlanRecord::Delta(_)));
            (h, s.plan(&h).unwrap())
        })
        .collect();
    (plans, deltas)
}

/// What a whole PLAN 1 of `p` does not hold: the first field its decode changes, else the first
/// sealed item whose outcome encoding 1 does not allow.
fn lost_in_plan_one(p: &Plan) -> Option<(String, Option<SealedItem>)> {
    let (record, _) = plan_record::decode_body(PLAN_DELTA_ENCODING, &full_body(p)).unwrap();
    let PlanRecord::Full(q) = record else {
        panic!("a whole version decodes whole");
    };
    let fields = [
        ("stable", q.stable == p.stable),
        ("prev", q.prev == p.prev),
        ("view", q.view == p.view),
        ("proposal", q.proposal == p.proposal),
        ("answers", q.answers == p.answers),
        ("heads", q.heads == p.heads),
        ("provenance", q.provenance == p.provenance),
        ("seal", q.seal == p.seal),
    ];
    if let Some((name, _)) = fields.iter().find(|(_, same)| !same) {
        return Some((name.to_string(), None));
    }
    let seal = q.seal?;
    let (n, item) = seal
        .items
        .into_iter()
        .enumerate()
        .find(|(_, i)| !outcome_allowed_in(PLAN_DELTA_ENCODING, i.kind, &i.edge, i.outcome))?;
    Some((format!("seal.items[{n}].outcome"), Some(item)))
}

/// A store whose landing seals `items` in a raw whole version of encoding `encoding`: what its
/// object check says.
fn check_of_seal_in(items: Vec<SealedItem>, encoding: u16) -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let mut s = store(&dir.path().join("s"));
    s.set_held(true).unwrap();
    let proposal = s.propose("work", "first", writer()).unwrap();
    let bound = Plan {
        stable: None,
        prev: None,
        view: "work".into(),
        proposal: Some(proposal),
        answers: vec![],
        heads: vec![],
        provenance: writer(),
        seal: None,
        read_identity: None,
    };
    let frame = s.select_plan_frame(&bound, &[]).unwrap();
    let first = frame.hash();
    s.write_guarded_for_tests(vec![frame.into_item(), ref_frame(first)])
        .unwrap();
    s.seal(vec![]).unwrap();
    s.set_held(false).unwrap();
    s.set_held(true).unwrap();
    let landing = s.land(&proposal, human()).unwrap();
    let version = s.landing(&landing).unwrap().proposal;
    let seal = Plan {
        stable: Some(first),
        prev: Some(first),
        proposal: Some(version),
        seal: Some(PlanSeal {
            landing,
            version,
            decisions: vec![],
            items,
        }),
        ..bound
    };
    let body = full_body(&seal);
    s.write_guarded_for_tests(vec![
        (
            codec::raw_kind(kinds::PLAN, encoding),
            [&encoding.to_le_bytes()[..], &body].concat(),
        ),
        ref_frame(encoded_hash(encoding, &body)),
    ])
    .unwrap();
    s.seal(vec![]).unwrap();
    s.set_held(false).unwrap();
    match s.check_objects() {
        Ok(_) => Ok(()),
        Err(StoreError::Decode(m) | StoreError::Refused(m)) => Err(m),
        Err(e) => Err(e.to_string()),
    }
}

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

/// D-NS20R's kind of `neighbor_plan`: **capability**. A whole PLAN 1 shares PLAN 2's body, so it
/// decodes to the same stable, prev, view, proposal, heads, provenance, answers (the neighbor
/// evidence digests with them) and seal. It does not hold every plan that PLAN 2 writes: a seal
/// with a confirmed neighbor update (D-XDWH6) is an outcome that encoding 1 does not allow, and
/// the store calls such a PLAN 1 damage. The first lost field is that sealed item's outcome.
#[test]
fn r65012_plan_one_holds_neighbor_evidence_or_not() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../rdy-qa/fixtures/store");
    let mut names: Vec<_> = std::fs::read_dir(&fixtures)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let mut corpus = vec![];
    for name in &names {
        let copy = dir.path().join(name);
        copy_dir(&fixtures.join(name), &copy);
        let s = Store::open(&copy).unwrap_or_else(|e| panic!("{name}: {e}"));
        let (plans, deltas) = plans_of_encoding_two(&s);
        if !plans.is_empty() {
            corpus.push((name.clone(), plans, deltas));
        }
    }
    let s = generated(&dir.path().join("generated"));
    let (plans, deltas) = plans_of_encoding_two(&s);
    corpus.push(("generated".to_string(), plans, deltas));

    let measured: Vec<(&str, usize, usize, Vec<String>)> = corpus
        .iter()
        .map(|(name, plans, deltas)| {
            let lost = plans
                .iter()
                .filter_map(|(_, p)| lost_in_plan_one(p))
                .map(|(field, item)| {
                    let item = item.expect("only a sealed item is lost");
                    assert_eq!(
                        (item.kind, item.edge.as_str(), item.outcome),
                        (PlanKind::Update, NEIGHBOR_EDGE, PlanOutcome::Confirmed),
                        "{name}: {field}"
                    );
                    field
                })
                .collect();
            (name.as_str(), plans.len(), *deltas, lost)
        })
        .collect();
    let generated_at = neighbor_items()
        .iter()
        .position(|i| i.kind == PlanKind::Update)
        .unwrap();
    assert_eq!(
        measured,
        [
            (
                "neighbor-plan-1",
                5,
                3,
                vec!["seal.items[0].outcome".to_string()]
            ),
            (
                "generated",
                4,
                3,
                vec![format!("seal.items[{generated_at}].outcome")]
            ),
        ]
    );

    // the store's own rule on that first loss: PLAN 2 holds it, a whole PLAN 1 of it is damage
    let (_, item) = corpus[0]
        .1
        .iter()
        .find_map(|(_, p)| lost_in_plan_one(p))
        .unwrap();
    let item = item.unwrap();
    assert_eq!(
        check_of_seal_in(vec![item.clone()], PLAN_NEIGHBOR_ENCODING),
        Ok(())
    );
    let damage = check_of_seal_in(vec![item], PLAN_DELTA_ENCODING).unwrap_err();
    assert!(damage.ends_with("invalid seal"), "{damage}");
}
