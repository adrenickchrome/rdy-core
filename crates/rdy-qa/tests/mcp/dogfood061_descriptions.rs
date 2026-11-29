//! r611 (D-XF2HP, D-P4ZQ7, D-F7FGR): the published tool text explains decision reversibility,
//! the queue's presentation fields and the all_recommended pre-check.
use rdy_engine::engine::Local;
use rdy_mcp::tools::{McpState, rdy_answer, rdy_pending, rdy_session};
use rdy_qa::fixtures::{land, project, seed_doc, write};
use rdy_qa::mcp::McpClient;
use serde_json::{Value, json};
use std::sync::Arc;

fn tool(tools: &[Value], name: &str) -> Value {
    tools
        .iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("{name} is listed"))
        .clone()
}

/// D-XF2HP: the schema descriptions of `rdy_decide`, read from tools/list.
#[test]
fn r6111_decide_schema_explains_reversibility_and_application() {
    let (d, r) = project();
    drop(r);
    let mut c = McpClient::start(d.path());
    // the parameter notes are full help's (D-6XAC2: the listing omits long notes)
    let tools = c.full_tools();
    let decide = tool(&tools, "rdy_decide");
    let props = &decide["inputSchema"]["properties"];
    assert_eq!(
        props["reversibility"]["description"].as_str().unwrap(),
        "two_way or one_way. one_way means the decision cannot be taken back; it raises its own confirm card beside the approve card."
    );
    assert_eq!(
        props["statement"]["description"].as_str().unwrap(),
        "Write the content that applies the decision in the same proposal, or it raises its own confirm card."
    );
}

/// D-P4ZQ7, D-F7FGR: the pending and answer descriptions say what the reply holds.
#[test]
fn r6111_pending_and_answer_descriptions_match_the_reply() {
    let (d, mut r) = project();
    std::fs::write(d.path().join(".rdy/local.yaml"), "actor: human:qa\n").unwrap();
    let (_doc, section, _claim) = seed_doc(&mut r, "seed");
    land(&mut r, "seed").unwrap();
    write(
        &mut r,
        "qs",
        json!([{"op": "create", "type": "question", "parent": section,
            "fields": {"prompt": "Who approves refunds?", "options": ["Finance", "Support lead"]}}]),
    )
    .unwrap();
    land(&mut r, "qs").unwrap();
    // a small answered-question fixture: the reply carries `answered` as the text says
    let e = Arc::new(Local::new(r));
    let mut st = McpState::new(e);
    rdy_session(
        &mut st,
        serde_json::from_value(json!({"actor": "agent:relay", "run": "r1", "role": "writer"}))
            .unwrap(),
    )
    .unwrap();
    let q = rdy_pending(&mut st, serde_json::from_value(json!({})).unwrap()).unwrap();
    let item = q["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "answer")
        .expect("the question waits")
        .clone();
    assert!(item.get("answered").is_none(), "{item:#}");
    rdy_answer(
        &mut st,
        serde_json::from_value(json!({
            "ref": item["ref"], "option": "o1", "card_hash": item["card_hash"],
            "evidence": "Finance.", "question": "Who approves refunds?", "session_ref": "chat-7",
        }))
        .unwrap(),
    )
    .expect("the answer");
    let q = rdy_pending(&mut st, serde_json::from_value(json!({})).unwrap()).unwrap();
    let after = q["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["ref"] == item["ref"])
        .expect("the question stays answerable")
        .clone();
    assert!(after["answered"]["view"].is_string(), "{after:#}");
    assert!(after["answered"]["decision"].is_string(), "{after:#}");
    assert_eq!(after["card_hash"], item["card_hash"]);

    drop(st);
    let mut c = McpClient::start(d.path());
    // the descriptions are full help's (D-6XAC2: the listing shows a caption)
    let tools = c.full_tools();
    let pending = tool(&tools, "rdy_pending")["description"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        pending.ends_with("An approve item has exceptions (the sorted refs of its exception cards) and base_status (current or moved). base_status is outside the card and its hash. An answered question may have answered: {view, decision}; show that line below its unchanged card. The question stays answerable until its decision lands."),
        "{pending}"
    );
    let answer = tool(&tools, "rdy_answer")["description"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        answer.contains("Before all_recommended answers anything, it checks every listed ref. If one has no recommended option, the call refuses with E_BAD_INPUT and names every such ref. Answer each of those items on its own."),
        "{answer}"
    );
    assert!(!answer.contains("A defer card, a reaffirm card, and an approve card showing"));
}
