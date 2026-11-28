//! r617 (D-JXBMC): a decision whose body opens with its own statement warns `W_CARD_WORDS`.
//! The warning never refuses the write and never changes the stored text. `rdy_decide` and
//! `rdy_write` give the same warning.
use rdy_engine::Scope;
use rdy_engine::engine::Local;
use rdy_mcp::tools::*;
use rdy_model::BlockId;
use serde_json::{Value, json};

const STATEMENT: &str = "Balances live in one store";
const FIX: &str = "start the body after the statement, for example at Reason:";

fn mcp() -> (tempfile::TempDir, McpState, String) {
    let (d, r) = rdy_qa::fixtures::project();
    let mut st = McpState::new(std::sync::Arc::new(Local::new(r)));
    rdy_session(
        &mut st,
        serde_json::from_value(
            json!({"actor": "agent:designer", "run": "run-3", "role": "writer"}),
        )
        .unwrap(),
    )
    .unwrap();
    let res = rdy_write(&mut st, serde_json::from_value(json!({"ops": [
        {"op": "create", "type": "doc", "id": "$doc", "fields": {"title": "Register", "doc_type": "page"}},
        {"op": "create", "type": "section", "id": "$s", "parent": "$doc", "fields": {"title": "Rows"}}
    ]})).unwrap()).unwrap();
    let s = res["created"]["$s"].as_str().unwrap().to_string();
    (d, st, s)
}

/// The card-word warnings of a result, as (message, fix).
fn words(out: &Value) -> Vec<(String, String)> {
    out["warnings"]
        .as_array()
        .map(|w| {
            w.iter()
                .filter(|w| w["code"] == "W_CARD_WORDS")
                .map(|w| {
                    (
                        w["message"].as_str().unwrap().to_string(),
                        w["fix"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn stored_body(st: &McpState, id: &str) -> String {
    st.engine
        .read()
        .block(&Scope::View(st.view.clone()), &BlockId::parse(id).unwrap())
        .unwrap()
        .body
}

/// Writes a decision with `statement` and `body` through both tools; returns each result and
/// the id it created.
fn both(st: &mut McpState, s: &str, statement: &str, body: &str) -> [(Value, String); 2] {
    let decided = rdy_decide(
        st,
        serde_json::from_value(json!({
            "parent": s, "statement": statement, "body": body,
            "title": "Keep balances in one store", "why": "Two stores would drift apart."
        }))
        .unwrap(),
    )
    .unwrap();
    let id1 = decided["created"]["$decision"]
        .as_str()
        .unwrap()
        .to_string();
    let written = rdy_write(
        st,
        serde_json::from_value(json!({"ops": [
            {"op": "create", "type": "decision", "id": "$d", "parent": s, "body": body,
                "fields": {"statement": statement, "status": "proposed",
                    "title": "Keep balances in one store", "why": "Two stores would drift apart."}}
        ]}))
        .unwrap(),
    )
    .unwrap();
    let id2 = written["created"]["$d"].as_str().unwrap().to_string();
    [(decided, id1), (written, id2)]
}

fn repeated(id: &str) -> Vec<(String, String)> {
    vec![(
        format!("{id}'s body starts with its statement"),
        FIX.to_string(),
    )]
}

#[test]
fn r617_repeated_statement_warns_and_writes() {
    let (_d, mut st, s) = mcp();
    let warns = [
        STATEMENT.to_string(),
        format!("{STATEMENT}. Reason: one store is simpler."),
        "  BALANCES live in ONE store\n".to_string(),
        format!("{STATEMENT}\r\n\r\nReason: x"),
        format!("{STATEMENT}\r\nReason: x"),
        format!("\n\n{STATEMENT}: more"),
    ];
    for body in &warns {
        for (out, id) in both(&mut st, &s, STATEMENT, body) {
            assert_eq!(words(&out), repeated(&id), "{body:?}");
            assert_eq!(stored_body(&st, &id), *body, "the text is stored as given");
        }
    }
    let quiet = [
        format!("{STATEMENT}front is wider."),
        format!("Reason: x\n\n{STATEMENT}"),
        "Reason: the stores drift apart.".to_string(),
        String::new(),
        "   \n\n  ".to_string(),
    ];
    for body in &quiet {
        for (out, id) in both(&mut st, &s, STATEMENT, body) {
            assert_eq!(words(&out), vec![], "{body:?}");
            assert_eq!(stored_body(&st, &id), *body);
        }
    }
    // it follows the card-word warnings of the same block, in that order
    let out = rdy_write(
        &mut st,
        serde_json::from_value(json!({"ops": [
            {"op": "create", "type": "decision", "id": "$d", "parent": s, "body": STATEMENT,
                "fields": {"statement": STATEMENT, "status": "proposed"}}
        ]}))
        .unwrap(),
    )
    .unwrap();
    let id = out["created"]["$d"].as_str().unwrap();
    assert_eq!(
        words(&out),
        vec![
            (
                format!("{id} has no card title"),
                "add a plain-words title of 80 characters or fewer".to_string()
            ),
            (
                format!("{id} has no card why"),
                "add one line on why a person must answer it".to_string()
            ),
            (
                format!("{id}'s body starts with its statement"),
                FIX.to_string()
            ),
        ]
    );
    // a question never warns: its body is not a decision's
    let out = rdy_write(
        &mut st,
        serde_json::from_value(json!({"ops": [
            {"op": "create", "type": "question", "id": "$q", "parent": s, "body": STATEMENT,
                "fields": {"prompt": STATEMENT, "title": "t", "why": "w"}}
        ]}))
        .unwrap(),
    )
    .unwrap();
    assert!(
        !words(&out).iter().any(|(m, _)| m.contains("starts with")),
        "{out}"
    );
}
