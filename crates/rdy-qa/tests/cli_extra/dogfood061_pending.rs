//! r615 (D-P4ZQ7, D-F7FGR): the command line gives the queue's shared fields. `rdy --json
//! pending` is the engine's queue; `rdy pending` prints, after a card, `canon is <current|moved>
//! since proposal` for an approve card and the approver page's answered line for a question the
//! person answered, outside the card. `rdy answer --all-recommended` refuses a list with the
//! engine's refusal, naming every ref with no recommended option.
use rdy_engine::answer::relay::RelayInput;
use rdy_engine::answer::{AnswerRequest, answered_in_view};
use rdy_engine::pending::{CARD_MAX_TOKENS, ItemKind, PendingQuery};
use rdy_engine::{E_BAD_INPUT, Rdy, Session};
use rdy_model::Role;
use rdy_qa::daemon::Served;
use rdy_qa::fixtures::{approver, land, seed_doc, write, writer};
use rdy_qa::intake::{PERSON, TEST_SUMMARY};
use serde_json::{Value, json};
use std::process::Output;

/// Runs `f` on the project with the daemon stopped (it holds the store while it runs).
fn with_rdy<T>(s: &Served, f: impl FnOnce(&mut Rdy) -> T) -> T {
    s.stop();
    let mut r = Rdy::open(s.dir.path()).unwrap();
    let out = f(&mut r);
    r.close().unwrap();
    out
}

fn ok(args: &[&str], out: &Output) {
    assert!(
        out.status.success(),
        "rdy {args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The JSON of a command the person runs, which must succeed.
fn cli_json(s: &Served, args: &[&str]) -> Value {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    let out = s.rdy(&all);
    ok(&all, &out);
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("{e}: {text}"))
}

/// The text a command the person runs prints, which must succeed.
fn cli_text(s: &Served, args: &[&str]) -> String {
    let out = s.rdy(args);
    ok(args, &out);
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// The error JSON of a command the person runs, which must be refused.
fn cli_refused(s: &Served, args: &[&str]) -> Value {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    let out = s.rdy(&all);
    assert!(
        !out.status.success(),
        "rdy {all:?} should be refused: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let text = String::from_utf8_lossy(&out.stderr);
    serde_json::from_str(text.trim())
        .or_else(|_| serde_json::from_str(text.trim().lines().last().unwrap_or("")))
        .unwrap_or_else(|e| panic!("{e}: {text}"))
}

/// A question under `section` with `prompt`, recommending `recommended` when one is given, landed
/// from view `view`: its item ref.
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

fn queue(r: &Rdy) -> rdy_engine::pending::Pending {
    r.read()
        .pending(&PendingQuery {
            person: PERSON.into(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .unwrap()
}

/// D-P4ZQ7, D-F7FGR: `rdy --json pending` holds the engine's items whole, and `rdy pending`
/// prints each card as the JSON holds it, then its presentation line: the base status of an
/// approve card, and the answered line of a question the person answered in a view.
#[test]
fn r615_pending_marker_and_stable_card_match() {
    let s = Served::new();
    let (pref, qref, shown_hash) = with_rdy(&s, |r| {
        let (_doc, section, claim) = seed_doc(r, "seed");
        land(r, "seed").unwrap();
        let qref = question(r, "qs", &section, "Who approves refunds?", None);
        write(
            r,
            "a",
            json!([{"op": "update", "id": claim, "body": "one, now"}]),
        )
        .unwrap();
        let p = r
            .propose(&writer(), "a", "a", Some(TEST_SUMMARY))
            .expect("propose a");
        let shown = queue(r)
            .items
            .into_iter()
            .find(|i| i.r#ref == p.r#ref)
            .unwrap()
            .card_hash;
        // the person's answer, relayed by an agent
        let h = queue(r)
            .items
            .into_iter()
            .find(|i| i.r#ref == qref)
            .unwrap()
            .card_hash;
        let relay = Session::agent("agent:relay".into(), Some("r1".into()), Role::Writer).unwrap();
        r.answer(
            &relay,
            PERSON,
            AnswerRequest {
                r#ref: qref.clone(),
                option: "o1".into(),
                card_hash: Some(h),
                relay: RelayInput {
                    relayed_by: None,
                    evidence: Some("Finance.".into()),
                    question: Some("Who approves refunds?".into()),
                    session_ref: Some("chat-7".into()),
                    kind: None,
                },
                ..AnswerRequest::default()
            },
        )
        .expect("the answer");
        // an unrelated landing
        write(
            r,
            "other",
            json!([{"op": "create", "type": "doc", "fields": {"name": "other", "title": "Other", "doc_type": "overview"}}]),
        )
        .unwrap();
        land(r, "other").unwrap();
        (p.r#ref, qref, shown)
    });
    let v = cli_json(&s, &["pending", "--max-tokens", "20000"]);
    let text = cli_text(&s, &["pending", "--max-tokens", "20000"]);
    let (engine, found) = with_rdy(&s, |r| {
        let q = queue(r);
        let item = q.items.iter().find(|i| i.r#ref == qref).unwrap().clone();
        let found = answered_in_view(&r.read(), PERSON, &item)
            .unwrap()
            .expect("the answer waits");
        (serde_json::to_value(&q).unwrap(), found)
    });
    assert_eq!(v["items"], engine["items"], "the engine's items");
    let item = |r: &str| -> Value {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["ref"] == r)
            .unwrap_or_else(|| panic!("no {r}: {v:#}"))
            .clone()
    };
    let approve = item(&pref);
    assert_eq!(approve["base_status"], "moved", "{approve:#}");
    assert_eq!(approve["exceptions"], json!([]));
    assert_eq!(approve["card_hash"], shown_hash.as_str());
    let card = approve["card"].as_str().unwrap();
    assert!(
        text.contains(&format!("{card}\ncanon is moved since proposal\n")),
        "{text}"
    );
    let question = item(&qref);
    assert_eq!(
        question["answered"],
        json!({"view": found.view, "decision": found.decision})
    );
    let card = question["card"].as_str().unwrap();
    let line = format!(
        "You answered this in view {}: {}. It lands with that view's next proposal. Another answer records a second decision.",
        found.view, found.decision
    );
    assert!(text.contains(&format!("{card}\n{line}\n")), "{text}");
    assert!(
        !card.contains("You answered"),
        "the line is outside the card"
    );
}

/// D-F7FGR: `rdy answer --all-recommended` names every ref with no recommended option, with the
/// engine's refusal word for word, and writes nothing.
#[test]
fn r615_batch_refusal_lists_all_refs() {
    let s = Served::new();
    let (rec, bare, bare2, engine) = with_rdy(&s, |r| {
        let (_doc, section, _claim) = seed_doc(r, "seed");
        land(r, "seed").unwrap();
        let rec = question(r, "q1", &section, "Who approves refunds?", Some("Finance"));
        let bare = question(r, "q2", &section, "Who signs off?", None);
        let bare2 = question(r, "q3", &section, "Who reviews?", None);
        let seq = r.read().seq();
        let refs = vec![bare.clone(), rec.clone(), bare2.clone()];
        let e = r
            .answer_all_recommended(&approver(), PERSON, &refs, &[], RelayInput::default())
            .unwrap_err();
        assert_eq!(r.read().seq(), seq, "the engine wrote nothing");
        (rec, bare, bare2, e)
    });
    assert_eq!(
        (engine.code, engine.message.as_str(), engine.fix.as_str()),
        (
            E_BAD_INPUT,
            format!("{bare}, {bare2} have no recommended option").as_str(),
            "answer each item on its own"
        )
    );
    let refused = cli_refused(&s, &["answer", "--all-recommended", &bare, &rec, &bare2]);
    assert_eq!(refused["code"], engine.code, "{refused}");
    assert_eq!(refused["message"], engine.message.as_str(), "{refused}");
    assert_eq!(refused["fix"], engine.fix.as_str(), "{refused}");
    with_rdy(&s, |r| {
        for q in [&rec, &bare, &bare2] {
            assert!(r.read().reader().answer_of(q).unwrap().is_none(), "{q}");
        }
    });
}
