//! r615 (D-P4ZQ7, D-F7FGR; related D-AAQ9Z, D-GV465, D-ME2HD, D-WQVGT, D-YAVSB, D-YFDG3,
//! D-91DEW): review cards bind stable facts, and the queue shows the person's waiting answers.
//!
//! - The approve card's Base fact reads `canon at <base>`. Whether canon moved since is
//!   `base_status`, outside the card and its hash, so an unrelated landing leaves the hash.
//! - The approve reason follows which cards stand beside the batch, not their answers, so
//!   accepting the deferral card leaves the hash too.
//! - A landing in the version's reach still refuses the approval with `E_PROPOSAL_MOVED` and a
//!   corrected card (D-ME2HD freshness).
//! - The Exceptions fact names the ref of each exception card; `exceptions` holds them all.
//! - A question the person answered carries `answered: {view, decision}` while an open view
//!   holds the answer; its card, options and hash stay.
//! - `all_recommended` refuses the whole list, before it writes, naming every ref that has no
//!   recommended option, within the bounds of O8.
use rdy_engine::answer::relay::RelayInput;
use rdy_engine::answer::{AnswerRequest, answered_in_view};
use rdy_engine::check::api::{ReviewRequest, run_review};
use rdy_engine::engine::{Local, with_writer_result};
use rdy_engine::pending::{
    APPROVE_REASON_BESIDE, APPROVE_REASON_CARDS, CARD_MAX_TOKENS, ExceptionKind, Item, ItemKind,
    Pending, PendingQuery,
};
use rdy_engine::plan::{PlanAnswerInput, ProposePlanRequest};
use rdy_engine::semantic::api::run_review_submit;
use rdy_engine::semantic::submit::{CitationRequest, ReviewSubmitRequest};
use rdy_engine::{
    DecisionInput, E_BAD_INPUT, E_PROPOSAL_MOVED, Engine, LandOptions, ProposalInfo, Rdy, RdyError,
    Session,
};
use rdy_model::plan::{PlanAct, PlanKind, item_display, item_hash};
use rdy_model::{BlockId, Hash, Role};
use rdy_qa::fixtures::{approver, land, project, write, writer};
use rdy_qa::intake::{PERSON, TEST_SUMMARY, batch_project};
use rdy_qa::tensions::{ag, j_typo, put_j, upd};
use rdy_store::segment::Location;
use serde_json::{Value, json};

// ---- the project ----

fn id(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

/// Canon: doc `spec`, section `Rules`, claims a, c, b (references a and c), q (references a)
/// and z, which nothing references.
struct Spec {
    s: String,
    a: String,
    b: String,
    c: String,
    q: String,
    z: String,
}

fn spec(r: &mut Rdy) -> Spec {
    let w = write(
        r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$a", "parent": "$s", "body": "A holds 30 days."},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "C stands."},
            {"op": "create", "type": "claim", "id": "$b", "parent": "$s", "body": "B builds on {{$a}} and {{$c}}."},
            {"op": "create", "type": "claim", "id": "$q", "parent": "$s", "body": "Q builds on {{$a}}."},
            {"op": "create", "type": "claim", "id": "$z", "parent": "$s", "body": "Z stands alone."}
        ]),
    )
    .unwrap();
    land(r, "seed").unwrap();
    let get = |k: &str| w.created[k].clone();
    Spec {
        s: get("$s"),
        a: get("$a"),
        b: get("$b"),
        c: get("$c"),
        q: get("$q"),
        z: get("$z"),
    }
}

fn edit(r: &mut Rdy, view: &str, target: &str, body: &str) {
    write(
        r,
        view,
        json!([{"op": "update", "id": target, "body": body}]),
    )
    .unwrap_or_else(|e| panic!("edit {target} in {view}: {e}"));
}

fn defer(cause: &str, subject: &str, reason: &str) -> PlanAnswerInput {
    PlanAnswerInput {
        item: item_display(&item_hash(&id(cause), subject, PlanKind::Confirm)),
        act: PlanAct::Defer,
        reason: Some(reason.into()),
    }
}

fn propose(r: &mut Rdy, view: &str, answers: &[PlanAnswerInput]) -> ProposalInfo {
    r.propose_plan(
        &writer(),
        ProposePlanRequest {
            summary: Some(TEST_SUMMARY),
            plan_answers: answers,
            ..ProposePlanRequest::new(view, view)
        },
    )
    .unwrap_or_else(|e| panic!("propose {view}: {e}"))
}

/// View `w` changes a and defers b's and q's confirm items: the version, with a deferral card.
fn deferred(r: &mut Rdy, s: &Spec) -> ProposalInfo {
    edit(r, "w", &s.a, "A holds 60 days.");
    propose(
        r,
        "w",
        &[
            defer(&s.a, &s.b, "b waits for the review"),
            defer(&s.a, &s.q, "q waits for the rewrite"),
        ],
    )
}

/// An accepted decision under `section` with `statement`, depending on `depends_on`, of
/// reversibility `reversibility`, made in view `view` and landed.
fn decision(
    r: &mut Rdy,
    view: &str,
    section: &str,
    statement: &str,
    depends_on: &[&str],
    reversibility: &str,
) -> String {
    let d = r
        .decide(
            &writer(),
            view,
            DecisionInput {
                parent: section.into(),
                statement: statement.into(),
                depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
                reversibility: Some(reversibility.into()),
                ..Default::default()
            },
        )
        .unwrap_or_else(|e| panic!("decide {statement}: {e}"));
    let out = d.created["$decision"].clone();
    land(r, view).unwrap();
    out
}

/// A landing that touches no block of any open version: a new doc.
fn unrelated_landing(r: &mut Rdy, view: &str) {
    write(
        r,
        view,
        json!([{"op": "create", "type": "doc", "fields": {"name": view, "title": "Other", "doc_type": "overview"}}]),
    )
    .unwrap();
    land(r, view).unwrap();
}

// ---- the queue ----

fn queue_for(r: &Rdy, person: &str) -> Pending {
    r.read()
        .pending(&PendingQuery {
            person: person.into(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .expect("pending")
}

fn queue(r: &Rdy) -> Pending {
    queue_for(r, PERSON)
}

fn item_of(r: &Rdy, r#ref: &str) -> Item {
    queue(r)
        .items
        .into_iter()
        .find(|i| i.r#ref == r#ref)
        .unwrap_or_else(|| panic!("no item {ref}"))
}

/// The item as `rdy_pending` serializes it.
fn wire(i: &Item) -> Value {
    serde_json::to_value(i).unwrap()
}

fn fact(i: &Item, name: &str) -> String {
    i.facts
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("no fact {name}: {:#?}", i.facts))
        .value
        .clone()
}

/// The approve option's reason.
fn reason(i: &Item) -> String {
    i.options[0]
        .recommended
        .as_ref()
        .expect("approve is recommended")
        .reason()
        .to_string()
}

/// The refs of the confirm cards beside batch `pref`, in queue order.
fn confirms(q: &Pending, pref: &str) -> Vec<String> {
    q.items
        .iter()
        .filter(|i| i.kind == ItemKind::Confirm && i.batch.as_deref() == Some(pref))
        .map(|i| i.r#ref.clone())
        .collect()
}

/// The card line of fact `name`, its name and padding cut.
fn card_line(i: &Item, name: &str) -> String {
    i.card
        .lines()
        .find(|l| l.trim_start().starts_with(name))
        .unwrap_or_else(|| panic!("no {name} line: {}", i.card))
        .trim_start()
        .trim_start_matches(name)
        .trim()
        .to_string()
}

fn log_end(r: &Rdy) -> Location {
    r.store().log_end()
}

/// The person's own answer `option` to `item`, bound to `card_hash` when one is given.
fn answer_local(
    r: &mut Rdy,
    item: &str,
    option: &str,
    card_hash: Option<&str>,
) -> Result<rdy_engine::answer::AnswerInfo, RdyError> {
    r.answer(
        &approver(),
        PERSON,
        AnswerRequest {
            r#ref: item.into(),
            option: option.into(),
            card_hash: card_hash.map(str::to_string),
            ..AnswerRequest::default()
        },
    )
}

fn relay_agent() -> Session {
    Session::agent("agent:relay".into(), Some("r1".into()), Role::Writer).unwrap()
}

fn words() -> RelayInput {
    RelayInput {
        relayed_by: None,
        evidence: Some("Yes, that one.".into()),
        question: Some("Shall I record your answer?".into()),
        session_ref: Some("chat-7".into()),
        kind: None,
    }
}

/// The person's answer `option` to `item`, relayed by agent:relay with the card the queue shows.
fn relay(r: &mut Rdy, item: &str, option: &str) -> rdy_engine::answer::AnswerInfo {
    let h = item_of(r, item).card_hash;
    r.answer(
        &relay_agent(),
        PERSON,
        AnswerRequest {
            r#ref: item.into(),
            option: option.into(),
            card_hash: Some(h),
            relay: words(),
            ..AnswerRequest::default()
        },
    )
    .unwrap_or_else(|e| panic!("relay {item}: {e}"))
}

/// A question in canon under `section` with `prompt` and two options, recommending `recommended`
/// when one is given: its item ref.
fn question(
    r: &mut Rdy,
    view: &str,
    section: &str,
    prompt: &str,
    recommended: Option<&str>,
) -> String {
    let mut fields = json!({"prompt": prompt, "options": ["Finance", "Support lead"]});
    if let Some(label) = recommended {
        fields["recommended"] = json!(label);
        fields["recommend_reason"] = json!("finance owns refunds");
    }
    let w = write(
        r,
        view,
        json!([{"op": "create", "type": "question", "id": "$q", "parent": section, "fields": fields}]),
    )
    .unwrap();
    land(r, view).unwrap();
    let qid = w.created["$q"].clone();
    queue(r)
        .items
        .into_iter()
        .find(|i| i.kind == ItemKind::Answer && i.r#ref.starts_with(&format!("{qid}@")))
        .expect("the question")
        .r#ref
}

// ---- stable cards (D-P4ZQ7) ----

/// D-P4ZQ7: the Base fact is the base alone; `base_status` says whether canon moved. An
/// unrelated landing and an accepted deferral card leave the approve card, its reason and its
/// hash, and the approval bound to the card shown first lands.
#[test]
fn r615_card_hash_ignores_unrelated_canon_and_deferral_answers() {
    let (_d, mut r) = project();
    let s = spec(&mut r);
    let base = r.read().canon_head().unwrap();
    let p = deferred(&mut r, &s);
    let shown = item_of(&r, &p.r#ref);
    assert_eq!(fact(&shown, "Base"), format!("canon at {}", base.short()));
    assert_eq!(
        card_line(&shown, "Base"),
        format!("canon at {}", base.short())
    );
    assert_eq!(wire(&shown)["base_status"], "current", "{}", wire(&shown));
    assert!(!shown.card.contains("current"), "{}", shown.card);
    assert_eq!(reason(&shown), APPROVE_REASON_CARDS);
    // an unrelated landing: canon moved, the card did not
    unrelated_landing(&mut r, "other");
    let moved = item_of(&r, &p.r#ref);
    assert_eq!(wire(&moved)["base_status"], "moved", "{}", wire(&moved));
    assert_eq!(fact(&moved, "Base"), format!("canon at {}", base.short()));
    assert_eq!(moved.card, shown.card);
    assert_eq!(moved.card_hash, shown.card_hash);
    assert_eq!(reason(&moved), APPROVE_REASON_CARDS);
    // the deferral card accepted: the card beside the batch is still the reason, not its answer
    answer_local(&mut r, &format!("defer:{}", p.r#ref), "o1", None).unwrap();
    let accepted = item_of(&r, &p.r#ref);
    assert_eq!(reason(&accepted), APPROVE_REASON_CARDS);
    assert_eq!(accepted.card_hash, shown.card_hash);
    assert_eq!(wire(&accepted)["base_status"], "moved");
    // the approval bound to the card shown before both lands: nothing in its reach moved
    let info = answer_local(&mut r, &p.r#ref, "approve", Some(&shown.card_hash))
        .expect("the shown card lands");
    assert!(info.landing.is_some());
}

/// D-ME2HD, D-WQVGT: a landing that changed a block of the version's reach still refuses the
/// approval with `E_PROPOSAL_MOVED`, with the corrected card, and writes no landing; the
/// corrected card's hash lands.
#[test]
fn r615_reach_changes_still_refuse_approval() {
    let (_d, mut r) = project();
    let w = put_j(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$n", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$t", "parent": "$n", "fields": {"title": "Ideas"}},
            {"op": "create", "type": "claim", "id": "$x", "parent": "$t", "body": "X holds."},
            {"op": "create", "type": "claim", "id": "$y", "parent": "$t", "body": "Y builds on {{$x}}."}
        ]),
        j_typo(),
    );
    land(&mut r, "seed").unwrap();
    let (x, y) = (w.created["$x"].clone(), w.created["$y"].clone());
    put_j(&mut r, "a", upd(&id(&x), "X holds twice."), j_typo());
    let base = r.read().canon_head().unwrap();
    let p = r
        .propose(&writer(), "a", "a", Some(TEST_SUMMARY))
        .expect("propose a");
    assert!(p.ready, "{:#?}", p.issues);
    let shown = item_of(&r, &p.r#ref);
    // an unrelated landing keeps the card
    unrelated_landing(&mut r, "other");
    assert_eq!(item_of(&r, &p.r#ref).card_hash, shown.card_hash);
    // a landing in its reach (y builds on x): the queue still shows the card the person saw
    put_j(
        &mut r,
        "l",
        upd(&id(&y), &format!("Y builds on {{{{{x}}}}} twice.")),
        j_typo(),
    );
    let l: Hash = land(&mut r, "l").unwrap().parse().unwrap();
    let before = item_of(&r, &p.r#ref);
    assert_eq!(before.card_hash, shown.card_hash);
    assert_eq!(wire(&before)["base_status"], "moved");
    let head = r.read().canon_head();
    let e = answer_local(&mut r, &p.r#ref, "approve", Some(&shown.card_hash)).unwrap_err();
    assert_eq!(e.code, E_PROPOSAL_MOVED, "{e:#?}");
    assert_eq!(
        e.message,
        format!(
            "proposal {} moved: landing {} changed {y} after its assessment",
            p.r#ref,
            l.short()
        )
    );
    assert_eq!(r.read().canon_head(), head, "nothing landed");
    let fresh = item_of(&r, &p.r#ref);
    assert_eq!(
        e.corrected,
        Some(
            json!({"card": {"ref": fresh.r#ref, "card_hash": fresh.card_hash, "card": fresh.card}})
        )
    );
    assert_eq!(fact(&fresh, "Base"), format!("canon at {}", base.short()));
    let info = answer_local(&mut r, &p.r#ref, "approve", Some(&fresh.card_hash))
        .expect("the corrected card lands");
    assert!(info.landing.is_some());
}

/// D-P4ZQ7: the Exceptions fact names each exception card's ref, `<n>: <ref>, <ref>`, sorted;
/// `exceptions` holds the same refs, answered or not; none is `none` and `[]`. A one_way
/// re-affirmation is an exception card too.
#[test]
fn r615_exceptions_name_every_card_in_order() {
    // zero and one
    let (_d, mut r) = project();
    let s = spec(&mut r);
    edit(&mut r, "plain", &s.z, "Z stands still.");
    let plain = propose(&mut r, "plain", &[]);
    let i = item_of(&r, &plain.r#ref);
    assert_eq!(fact(&i, "Exceptions"), "none");
    assert_eq!(wire(&i)["exceptions"], json!([]), "{}", wire(&i));
    r.decide(
        &writer(),
        "one",
        DecisionInput {
            parent: s.s.clone(),
            statement: "Hold C".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let one = propose(&mut r, "one", &[]);
    let q = queue(&r);
    let refs = confirms(&q, &one.r#ref);
    assert_eq!(refs.len(), 1, "{refs:?}");
    let i = item_of(&r, &one.r#ref);
    assert_eq!(fact(&i, "Exceptions"), format!("1: {}", refs[0]));
    assert_eq!(card_line(&i, "Exceptions"), format!("1: {}", refs[0]));
    assert_eq!(wire(&i)["exceptions"], json!(refs));
    assert_eq!(reason(&i), APPROVE_REASON_BESIDE);

    // many, then answered
    let (_d2, mut r, b) = batch_project();
    let q = queue(&r);
    let mut refs = confirms(&q, &b.r#ref);
    assert_eq!(refs.len(), 4, "{refs:?}");
    refs.sort();
    let shown = q.items.iter().find(|i| i.r#ref == b.r#ref).unwrap().clone();
    let want = format!("4: {}", refs.join(", "));
    assert_eq!(fact(&shown, "Exceptions"), want);
    assert_eq!(wire(&shown)["exceptions"], json!(refs));
    let one_way = refs
        .iter()
        .find(|r| r.starts_with(&format!("{}@", b.one_way)))
        .unwrap()
        .clone();
    answer_local(&mut r, &one_way, "confirm", None).unwrap();
    let q = queue(&r);
    assert!(!confirms(&q, &b.r#ref).contains(&one_way), "answered");
    let after = q.items.iter().find(|i| i.r#ref == b.r#ref).unwrap();
    assert_eq!(
        fact(after, "Exceptions"),
        want,
        "an answered card is still named"
    );
    assert_eq!(wire(after)["exceptions"], json!(refs));
    assert_eq!(after.card_hash, shown.card_hash);

    // a one_way re-affirmation
    let (_d3, mut r) = project();
    let s = spec(&mut r);
    let d = decision(&mut r, "d1", &s.s, "Never drop A", &[&s.a], "one_way");
    edit(&mut r, "x", &s.a, "A holds 60 days.");
    land(&mut r, "x").unwrap();
    write(
        &mut r,
        "w",
        json!([{"op": "reaffirm", "id": d, "targets": [s.a], "reason": "A still fits."}]),
    )
    .unwrap();
    let p = propose(&mut r, "w", &[]);
    let q = queue(&r);
    let ex: Vec<&Item> = q
        .items
        .iter()
        .filter(|i| i.batch.as_deref() == Some(p.r#ref.as_str()) && i.kind == ItemKind::Confirm)
        .collect();
    assert_eq!(ex.len(), 1);
    assert_eq!(ex[0].exception, Some(ExceptionKind::ReaffirmOneWay));
    let i = item_of(&r, &p.r#ref);
    assert_eq!(fact(&i, "Exceptions"), format!("1: {}", ex[0].r#ref));
    assert_eq!(wire(&i)["exceptions"], json!([ex[0].r#ref]));
}

// ---- answered questions (D-F7FGR) ----

/// D-F7FGR: a question the person answered carries `answered: {view, decision}` while an open
/// view holds the answer, for that person only; its card, options and hash stay, and it stays
/// answerable. An excluded answer, a closed view and a landing take the marker away.
#[test]
fn r615_answered_marker_is_personal_and_not_hashed() {
    let fresh = || {
        let (d, mut r) = project();
        let s = spec(&mut r);
        let qref = question(&mut r, "qs", &s.s, "Who approves refunds?", None);
        (d, r, qref)
    };
    // an open view holds the answer
    let (_d, mut r, qref) = fresh();
    let before = item_of(&r, &qref);
    assert!(wire(&before).get("answered").is_none(), "{}", wire(&before));
    let info = relay(&mut r, &qref, "o1");
    let after = item_of(&r, &qref);
    let st = r.read();
    let found = answered_in_view(&st, PERSON, &after)
        .unwrap()
        .expect("waits");
    drop(st);
    assert_eq!(found.view, "r1");
    assert_eq!(
        wire(&after)["answered"],
        json!({"view": found.view, "decision": found.decision}),
        "{}",
        wire(&after)
    );
    assert_eq!(
        (&after.card, &after.card_hash, &after.options),
        (&before.card, &before.card_hash, &before.options),
        "the card is the same"
    );
    assert!(info.answer.is_some());
    // another person: no marker
    let other = queue_for(&r, "human:other")
        .items
        .into_iter()
        .find(|i| i.r#ref == qref)
        .expect("the question");
    assert!(wire(&other).get("answered").is_none(), "{}", wire(&other));
    // landing the view: the question leaves the queue
    let p = r
        .propose(&relay_agent(), "r1", "r1", Some(TEST_SUMMARY))
        .expect("propose r1");
    rdy_qa::intake::confirm_exceptions(&mut r, &approver(), &p.r#ref);
    r.land_with(&approver(), &p.r#ref, LandOptions::default())
        .expect("land r1");
    assert!(
        queue(&r).items.iter().all(|i| i.r#ref != qref),
        "a landed answer takes the question out"
    );

    // an excluded answer
    let (_d, mut r, qref) = fresh();
    let info = relay(&mut r, &qref, "o1");
    let change = r
        .read()
        .reader()
        .answer_of(&qref)
        .unwrap()
        .expect("an answer")
        .1
        .targets[0];
    assert!(wire(&item_of(&r, &qref))["answered"].is_object());
    r.view_exclude(&relay_agent(), "r1", &[change.to_string()], false)
        .expect("exclude");
    let excluded = item_of(&r, &qref);
    assert!(
        wire(&excluded).get("answered").is_none(),
        "{}",
        wire(&excluded)
    );
    assert!(info.answer.is_some());
    // still answerable: another answer records a second decision, and the marker names it
    relay(&mut r, &qref, "o2");
    let again = item_of(&r, &qref);
    assert_eq!(again.card_hash, excluded.card_hash);
    let st = r.read();
    let found = answered_in_view(&st, PERSON, &again)
        .unwrap()
        .expect("waits");
    drop(st);
    assert_eq!(
        wire(&again)["answered"],
        json!({"view": found.view, "decision": found.decision})
    );

    // a closed view
    let (_d, mut r, qref) = fresh();
    relay(&mut r, &qref, "o1");
    assert!(wire(&item_of(&r, &qref))["answered"].is_object());
    r.view_close(&relay_agent(), &["r1".to_string()], "")
        .expect("close");
    let closed = item_of(&r, &qref);
    assert!(wire(&closed).get("answered").is_none(), "{}", wire(&closed));
}

// ---- the batch pre-scan (D-F7FGR, O8) ----

/// The reviewer's verdict `verdict` on version `pref`, asked by `author` independently.
fn meaning_verdict(e: &dyn Engine, author: &Session, pref: &str, verdict: &str, cite: &BlockId) {
    let q = run_review(
        e,
        author,
        PERSON,
        true,
        None,
        ReviewRequest::from_value(
            json!({"op": "request", "check": "meaning_preservation", "subject": pref}),
        )
        .unwrap(),
    )
    .unwrap();
    let reviewer = Session::agent("agent:r".into(), Some("r".into()), Role::Reviewer).unwrap();
    run_review_submit(
        e,
        &reviewer,
        ReviewSubmitRequest {
            request: q["request"].as_str().unwrap().to_string(),
            case_hash: q["case_hash"].as_str().unwrap().to_string(),
            verdict: verdict.into(),
            citations: vec![CitationRequest {
                block: cite.to_string(),
                note: "the meaning moved".into(),
            }],
            severity: None,
            reason: Some("it reads otherwise".into()),
        },
    )
    .unwrap();
}

/// D-F7FGR: a list of recommended answers is refused whole, before any write, naming every ref
/// whose card has no recommended option, each once, in the order the list first names it: a
/// question with no recommendation, a deferral card, a re-affirmation card and approve cards held
/// by a cause or an open check verdict. A recommended question, a recommended approve card and a
/// ref that is not in the queue are not named.
#[test]
fn r615_all_recommended_reports_every_unrecommended_ref_before_writes() {
    let (_d, mut r) = project();
    let s = spec(&mut r);
    // a re-affirmation card: a decision on c, then c changes in canon
    decision(&mut r, "d1", &s.s, "Build on C", &[&s.c], "two_way");
    edit(&mut r, "x", &s.c, "C stands firm.");
    land(&mut r, "x").unwrap();
    // three questions: one recommends an option, two do not
    let rec = question(&mut r, "q1", &s.s, "Who approves refunds?", Some("Finance"));
    let bare = question(&mut r, "q2", &s.s, "Who signs off?", None);
    let bare2 = question(&mut r, "q3", &s.s, "Who reviews?", None);
    // a deferral card
    let p = deferred(&mut r, &s);
    // an approve card held by a not-recommended decision (D-3N83P)
    r.decide(
        &writer(),
        "h",
        DecisionInput {
            parent: s.s.clone(),
            statement: "Guests may edit".into(),
            recommend: Some("reject".into()),
            recommend_reason: Some("guests should not edit".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let held = propose(&mut r, "h", &[]);
    // an approve card held by an open check verdict (D-91DEW)
    put_j(
        &mut r,
        "a1",
        upd(&id(&s.z), "Z stands alone, now."),
        j_typo(),
    );
    let checked = r
        .propose(&ag("a1"), "a1", "a1", Some(TEST_SUMMARY))
        .expect("propose a1");
    let e = Local::new(r);
    meaning_verdict(&e, &ag("a1"), &checked.r#ref, "concern", &id(&s.z));
    let q = e
        .read()
        .pending(&PendingQuery {
            person: PERSON.into(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .unwrap();
    let card = |r: &str| -> Item {
        q.items
            .iter()
            .find(|i| i.r#ref == r)
            .unwrap_or_else(|| panic!("no {r}"))
            .clone()
    };
    let reaffirm = q
        .items
        .iter()
        .find(|i| i.kind == ItemKind::Reaffirm)
        .expect("a re-affirmation card")
        .r#ref
        .clone();
    let unrecommended = |i: &Item| i.options.iter().all(|o| o.recommended.is_none());
    let defer_ref = format!("defer:{}", p.r#ref);
    for r in [
        &bare,
        &bare2,
        &defer_ref,
        &reaffirm,
        &held.r#ref,
        &checked.r#ref,
    ] {
        assert!(unrecommended(&card(r)), "{r}");
    }
    assert!(!unrecommended(&card(&rec)));
    assert!(!unrecommended(&card(&p.r#ref)));
    let missing = "P-0123456789ab@9".to_string();
    let refs = vec![
        rec.clone(),
        bare.clone(),
        defer_ref.clone(),
        missing,
        bare.clone(),
        p.r#ref.clone(),
        reaffirm.clone(),
        held.r#ref.clone(),
        bare2.clone(),
        checked.r#ref.clone(),
        defer_ref.clone(),
    ];
    let end = e.read().seq();
    let answers = e
        .read()
        .reader()
        .answers_with_prefix("answer/")
        .unwrap()
        .len();
    let err = with_writer_result(&e, move |r| {
        r.answer_all_recommended(&approver(), PERSON, &refs, &[], RelayInput::default())
    })
    .unwrap_err();
    let named = [
        &bare,
        &defer_ref,
        &reaffirm,
        &held.r#ref,
        &bare2,
        &checked.r#ref,
    ]
    .map(|s| s.as_str())
    .join(", ");
    assert_eq!(
        (err.code, err.message.as_str(), err.fix.as_str()),
        (
            E_BAD_INPUT,
            format!("{named} have no recommended option").as_str(),
            "answer each item on its own"
        ),
        "{err:#?}"
    );
    assert_eq!(e.read().seq(), end, "nothing was written");
    assert_eq!(
        e.read()
            .reader()
            .answers_with_prefix("answer/")
            .unwrap()
            .len(),
        answers
    );
    assert!(e.read().reader().answer_of(&rec).unwrap().is_none());
    // one such ref keeps its own words
    let one = vec![rec.clone(), bare.clone()];
    let err = with_writer_result(&e, move |r| {
        r.answer_all_recommended(&approver(), PERSON, &one, &[], RelayInput::default())
    })
    .unwrap_err();
    assert_eq!(
        (err.code, err.message.as_str(), err.fix.as_str()),
        (
            E_BAD_INPUT,
            format!("{bare} has no recommended option").as_str(),
            "answer it on its own"
        )
    );
    assert!(e.read().reader().answer_of(&rec).unwrap().is_none());
}

/// O8: `all_recommended` takes at most 1000 refs and 1048576 bytes of refs in all; past either,
/// it is refused before it reads the queue. At the bounds, the list goes on to its answers (here
/// refs that are not item refs, refused in turn).
#[test]
fn r615_batch_prescan_bounds() {
    let (_d, mut r) = project();
    let end = log_end(&r);
    let mut all = |refs: Vec<String>| -> RdyError {
        r.answer_all_recommended(&approver(), PERSON, &refs, &[], RelayInput::default())
            .unwrap_err()
    };
    let not_item = |e: &RdyError| {
        assert_eq!(e.code, E_BAD_INPUT, "{e:#?}");
        assert!(e.message.ends_with("is not an item ref"), "{e:#?}");
    };
    let bounded = |e: &RdyError, message: &str| {
        assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            (E_BAD_INPUT, message, "send fewer refs"),
            "{e:#?}"
        );
    };
    // 1000 refs, 1001 refs
    not_item(&all(vec!["x".to_string(); 1000]));
    bounded(
        &all(vec!["x".to_string(); 1001]),
        "all_recommended takes at most 1000 refs",
    );
    // 1048576 bytes in 1000 refs, then one byte more
    let mut refs = vec!["y".repeat(1049); 999];
    refs.push("y".repeat(1_048_576 - 999 * 1049));
    assert_eq!(refs.iter().map(String::len).sum::<usize>(), 1_048_576);
    not_item(&all(refs.clone()));
    refs[999].push('y');
    bounded(&all(refs), "all_recommended refs exceed 1048576 bytes");
    // the card-hash count is checked first, as before
    let e = all_with_hashes(&mut r, vec!["x".to_string(); 1001], vec!["h".to_string()]);
    assert_eq!(
        e.message,
        "1001 refs and 1 card hashes: give one card hash for each ref"
    );
    assert_eq!(log_end(&r), end, "nothing was written");
}

fn all_with_hashes(r: &mut Rdy, refs: Vec<String>, hashes: Vec<String>) -> RdyError {
    r.answer_all_recommended(&approver(), PERSON, &refs, &hashes, RelayInput::default())
        .unwrap_err()
}
