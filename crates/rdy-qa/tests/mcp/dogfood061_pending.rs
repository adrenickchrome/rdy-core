//! r615 (D-P4ZQ7, D-F7FGR): the chat path gives the queue's shared fields. `rdy_pending` is the
//! engine's queue as JSON: an approve item's `exceptions` and `base_status`, and a question's
//! `answered`, with the card and its hash unchanged. `rdy_answer {all_recommended}` refuses a
//! list naming every ref with no recommended option, with the engine's refusal.
use rdy_engine::answer::answered_in_view;
use rdy_engine::answer::relay::RelayInput;
use rdy_engine::engine::{Local, with_writer_result};
use rdy_engine::pending::{CARD_MAX_TOKENS, PendingQuery};
use rdy_engine::{E_BAD_INPUT, Engine, Rdy, Session};
use rdy_mcp::tools::{McpState, rdy_answer, rdy_pending, rdy_session};
use rdy_model::Role;
use rdy_qa::fixtures::{land, project, seed_doc, write, writer};
use rdy_qa::intake::{PERSON, TEST_SUMMARY};
use serde_json::{Value, json};
use std::sync::Arc;

/// A question under `section` with `prompt`, recommending `recommended` when one is given, landed
/// from view `view`.
fn question(r: &mut Rdy, view: &str, section: &str, prompt: &str, recommended: Option<&str>) {
    let mut fields = json!({"prompt": prompt, "options": ["Finance", "Support lead"]});
    if let Some(label) = recommended {
        fields["recommended"] = json!(label);
        fields["recommend_reason"] = json!("finance owns refunds");
    }
    write(
        r,
        view,
        json!([{"op": "create", "type": "question", "parent": section, "fields": fields}]),
    )
    .unwrap();
    land(r, view).unwrap();
}

/// The project's person is [`PERSON`], as the chat path reads it.
fn person_is_qa(dir: &std::path::Path) {
    std::fs::write(dir.join(".rdy/local.yaml"), "actor: human:qa\n").unwrap();
}

/// An MCP state on `e` with the agent session `agent:relay`, run `r1`.
fn agent_state(e: &Arc<Local>) -> McpState {
    let mut st = McpState::new(e.clone());
    rdy_session(
        &mut st,
        serde_json::from_value(json!({"actor": "agent:relay", "run": "r1", "role": "writer"}))
            .unwrap(),
    )
    .unwrap();
    st
}

/// The MCP queue, every card whole.
fn mcp_pending(st: &mut McpState) -> Value {
    rdy_pending(
        st,
        serde_json::from_value(json!({"max_tokens": CARD_MAX_TOKENS})).unwrap(),
    )
    .unwrap()
}

/// The engine's queue for the person in chat session `r1`, as JSON.
fn engine_pending(e: &dyn Engine) -> Value {
    let q = e
        .read()
        .pending(&PendingQuery {
            person: PERSON.into(),
            session_ref: Some("r1".into()),
            max_tokens: CARD_MAX_TOKENS,
        })
        .unwrap();
    serde_json::to_value(q).unwrap()
}

fn item_of(q: &Value, pred: impl Fn(&Value) -> bool) -> Value {
    q["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| pred(i))
        .unwrap_or_else(|| panic!("no such item: {q:#}"))
        .clone()
}

/// D-P4ZQ7, D-F7FGR: `rdy_pending` holds the engine's items whole. After the person's relayed
/// answer and an unrelated landing, the question carries `answered` (the view and decision the
/// engine's reader finds) and the approve item `exceptions: []` and `base_status: moved`; each
/// card and hash is the one shown before.
#[test]
fn r615_pending_marker_and_stable_card_match() {
    let (d, mut r) = project();
    person_is_qa(d.path());
    let (_doc, section, claim) = seed_doc(&mut r, "seed");
    land(&mut r, "seed").unwrap();
    question(&mut r, "qs", &section, "Who approves refunds?", None);
    write(
        &mut r,
        "a",
        json!([{"op": "update", "id": claim, "body": "one, now"}]),
    )
    .unwrap();
    let base = r.read().canon_head().unwrap();
    let p = r
        .propose(&writer(), "a", "a", Some(TEST_SUMMARY))
        .expect("propose a");
    let e = Arc::new(Local::new(r));
    let mut st = agent_state(&e);
    let q = mcp_pending(&mut st);
    let approve0 = item_of(&q, |i| i["ref"] == p.r#ref.as_str());
    let question0 = item_of(&q, |i| i["kind"] == "answer");
    assert_eq!(approve0["exceptions"], json!([]), "{approve0:#}");
    assert_eq!(approve0["base_status"], "current", "{approve0:#}");
    assert!(question0.get("answered").is_none(), "{question0:#}");
    // the person's answer, relayed over MCP
    rdy_answer(
        &mut st,
        serde_json::from_value(json!({
            "ref": question0["ref"], "option": "o1", "card_hash": question0["card_hash"],
            "evidence": "Finance.", "question": "Who approves refunds?", "session_ref": "chat-7",
        }))
        .unwrap(),
    )
    .expect("the answer");
    // an unrelated landing
    with_writer_result(&*e, |r| {
        write(
            r,
            "other",
            json!([{"op": "create", "type": "doc", "fields": {"name": "other", "title": "Other", "doc_type": "overview"}}]),
        )?;
        land(r, "other").map(|_| ())
    })
    .unwrap();
    let q = mcp_pending(&mut st);
    assert_eq!(
        q["items"],
        engine_pending(&*e)["items"],
        "the engine's items"
    );
    let approve = item_of(&q, |i| i["ref"] == p.r#ref.as_str());
    assert_eq!(approve["base_status"], "moved", "{approve:#}");
    assert_eq!(approve["exceptions"], json!([]));
    assert_eq!(approve["card_hash"], approve0["card_hash"]);
    assert_eq!(approve["card"], approve0["card"]);
    assert!(
        approve["card"]
            .as_str()
            .unwrap()
            .lines()
            .any(|l| l.trim_start().starts_with("Base")
                && l.trim_end()
                    .ends_with(&format!("canon at {}", base.short()))),
        "{}",
        approve["card"]
    );
    let question = item_of(&q, |i| i["ref"] == question0["ref"]);
    let shown = e
        .read()
        .pending(&PendingQuery {
            person: PERSON.into(),
            session_ref: Some("r1".into()),
            max_tokens: CARD_MAX_TOKENS,
        })
        .unwrap()
        .items
        .into_iter()
        .find(|i| i.r#ref == question0["ref"].as_str().unwrap())
        .unwrap();
    let found = answered_in_view(&e.read(), PERSON, &shown)
        .unwrap()
        .expect("the answer waits");
    assert_eq!(
        question["answered"],
        json!({"view": found.view, "decision": found.decision}),
        "{question:#}"
    );
    assert_eq!(found.view, "r1");
    assert_eq!(question["card_hash"], question0["card_hash"]);
    assert_eq!(question["card"], question0["card"]);
    assert_eq!(question["options"], question0["options"]);
}

/// D-F7FGR: `rdy_answer {all_recommended}` names every ref with no recommended option, the
/// engine's refusal word for word, and writes nothing.
#[test]
fn r615_batch_refusal_lists_all_refs() {
    let (d, mut r) = project();
    person_is_qa(d.path());
    let (_doc, section, _claim) = seed_doc(&mut r, "seed");
    land(&mut r, "seed").unwrap();
    question(
        &mut r,
        "q1",
        &section,
        "Who approves refunds?",
        Some("Finance"),
    );
    question(&mut r, "q2", &section, "Who signs off?", None);
    question(&mut r, "q3", &section, "Who reviews?", None);
    let e = Arc::new(Local::new(r));
    let mut st = agent_state(&e);
    let q = mcp_pending(&mut st);
    let items: Vec<Value> = q["items"].as_array().unwrap().to_vec();
    assert_eq!(items.len(), 3, "{q:#}");
    // queue order: by ref; the recommended one is any of the three
    let recommended = |i: &Value| {
        i["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["recommended"] == true)
    };
    let refs: Vec<String> = items
        .iter()
        .map(|i| i["ref"].as_str().unwrap().to_string())
        .collect();
    let hashes: Vec<String> = items
        .iter()
        .map(|i| i["card_hash"].as_str().unwrap().to_string())
        .collect();
    let bare: Vec<&str> = items
        .iter()
        .filter(|i| !recommended(i))
        .map(|i| i["ref"].as_str().unwrap())
        .collect();
    assert_eq!(bare.len(), 2);
    let seq = e.read().seq();
    // the engine's refusal
    let relay = Session::agent("agent:relay".into(), Some("r1".into()), Role::Writer).unwrap();
    let (r2, h2) = (refs.clone(), hashes.clone());
    let engine = with_writer_result(&*e, move |r| {
        r.answer_all_recommended(
            &relay,
            PERSON,
            &r2,
            &h2,
            RelayInput {
                relayed_by: None,
                evidence: Some("Yes, all of them.".into()),
                question: Some("Shall I answer them all?".into()),
                session_ref: Some("chat-7".into()),
                kind: None,
            },
        )
    })
    .unwrap_err();
    assert_eq!(
        (engine.code, engine.message.as_str(), engine.fix.as_str()),
        (
            E_BAD_INPUT,
            format!("{} have no recommended option", bare.join(", ")).as_str(),
            "answer each item on its own"
        )
    );
    // the chat path
    let list: Vec<Value> = refs
        .iter()
        .zip(&hashes)
        .map(|(r, h)| json!({"ref": r, "card_hash": h}))
        .collect();
    let mcp = rdy_answer(
        &mut st,
        serde_json::from_value(json!({
            "all_recommended": list,
            "evidence": "Yes, all of them.",
            "question": "Shall I answer them all?",
            "session_ref": "chat-7",
        }))
        .unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        (mcp.code, mcp.message.as_str(), mcp.fix.as_str()),
        (engine.code, engine.message.as_str(), engine.fix.as_str())
    );
    assert_eq!(e.read().seq(), seq, "nothing was written");
}
