//! adv1: an advisory warning is reported once per doc per MCP session; dtype1: a doc warns only
//! for its own type's skeleton, and rdy-standard's `page` type has none.
use rdy_engine::Rdy;
use rdy_engine::engine::Local;
use rdy_mcp::tools::*;
use serde_json::{Value, json};

fn session(st: &mut McpState) {
    rdy_session(
        st,
        serde_json::from_value(
            json!({"actor": "agent:designer", "run": "run-7", "role": "writer"}),
        )
        .unwrap(),
    )
    .unwrap();
}

fn state() -> (tempfile::TempDir, McpState) {
    let dir = tempfile::tempdir().unwrap();
    let r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let mut st = McpState::new(std::sync::Arc::new(Local::new(r)));
    session(&mut st);
    (dir, st)
}

fn write(st: &mut McpState, ops: Value) -> Value {
    rdy_write(st, serde_json::from_value(json!({"ops": ops})).unwrap()).unwrap()
}

fn skeleton(v: &Value) -> Vec<String> {
    v["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["code"] == "W_SKELETON_MISSING")
        .map(|w| w["message"].as_str().unwrap().to_string())
        .collect()
}

fn doc(st: &mut McpState, title: &str, doc_type: &str) -> (Value, String) {
    let v = write(
        st,
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"title": title, "doc_type": doc_type}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Notes"}}
        ]),
    );
    let s = v["created"]["$s"].as_str().unwrap().to_string();
    (v, s)
}

fn claim(st: &mut McpState, parent: &str, body: &str) -> Value {
    write(
        st,
        json!([{"op": "create", "type": "claim", "parent": parent, "body": body}]),
    )
}

#[test]
fn adv1_a_skeleton_warning_is_reported_once_per_doc_per_session() {
    let (_d, mut st) = state();
    let (first, s) = doc(&mut st, "Plan", "overview");
    assert_eq!(
        skeleton(&first),
        vec![
            "required section \"Summary\" is missing",
            "required section \"Goals\" is missing"
        ],
        "{first}"
    );
    assert!(first.get("warnings_repeated").is_none(), "{first}");
    let again = claim(&mut st, &s, "One.");
    assert!(skeleton(&again).is_empty(), "{again}");
    assert_eq!(again["warnings_repeated"], 2, "{again}");
    assert!(again["warnings"].is_array(), "the key stays: {again}");
    let (other, _) = doc(&mut st, "Plan two", "overview");
    assert_eq!(
        skeleton(&other).len(),
        2,
        "another doc warns on its own: {other}"
    );
    session(&mut st);
    let fresh = claim(&mut st, &s, "Two.");
    assert_eq!(
        skeleton(&fresh).len(),
        2,
        "a new session hears it again: {fresh}"
    );
}

/// D-S033V: the identity of a block warning is its block, its code and the session. Its words
/// are not: a doc whose type changes owes a new section, and its warning is the same repeat.
#[test]
fn adv1_a_block_warning_repeats_by_block_and_code_whatever_its_message() {
    let (_d, mut st) = state();
    let (first, _) = doc(&mut st, "Plan", "overview");
    let d = first["created"]["$d"].as_str().unwrap().to_string();
    assert_eq!(skeleton(&first).len(), 2, "{first}");
    let retyped = write(
        &mut st,
        json!([{"op": "update", "id": d, "fields": {"doc_type": "constraints"}}]),
    );
    assert!(
        skeleton(&retyped).is_empty(),
        "a new message of a spent identity is not told again: {retyped}"
    );
    assert_eq!(retyped["warnings_repeated"], 1, "{retyped}");
    session(&mut st);
    let fresh = write(
        &mut st,
        json!([{"op": "update", "id": d, "fields": {"title": "Plan 2"}}]),
    );
    assert_eq!(
        skeleton(&fresh),
        vec!["required section \"Constraints\" is missing"],
        "a new session hears the doc's present warning: {fresh}"
    );
}

#[test]
fn dtype1_a_doc_warns_only_for_its_own_types_skeleton() {
    let (_d, mut st) = state();
    let (page, _) = doc(&mut st, "Free form", "page");
    assert!(skeleton(&page).is_empty(), "page has no skeleton: {page}");
    let (constraints, _) = doc(&mut st, "Rules", "constraints");
    assert_eq!(
        skeleton(&constraints),
        vec!["required section \"Constraints\" is missing"],
        "only constraints' own section, never overview's: {constraints}"
    );
}

#[test]
fn adv1_rdy_schema_names_the_skeleton_warning_and_its_repeat_count() {
    let (_d, mut st) = state();
    let s = rdy_schema(&mut st, SchemaParams::default()).unwrap();
    let row = &s["errors"]["W_SKELETON_MISSING"];
    assert!(
        row["when"].as_str().is_some_and(
            |w| w.contains("once per doc per session") && w.contains("warnings_repeated")
        ),
        "{row}"
    );
    assert!(row["fix"].is_string(), "{row}");
}
