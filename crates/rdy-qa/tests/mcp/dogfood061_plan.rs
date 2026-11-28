//! One neighbor confirm per subject over MCP (D-TQ304): `rdy_plan` shows a subject's neighbor
//! confirm once with every changed cause, one answer closes it, the proposal carries it and the
//! landing seals the same group. The tools run in this process on a `Local` engine.
use rdy_engine::engine::Local;
use rdy_engine::{Rdy, RdyError};
use rdy_mcp::tools::{McpState, rdy_plan, rdy_propose, rdy_session};
use rdy_model::BlockId;
use rdy_model::plan::item_display;
use rdy_qa::edit_loop::write_cited_as;
use rdy_qa::fixtures::{as_agent, land, project, write};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

fn p<T: serde::de::DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

/// Canon: doc `spec` with section `Rules` and claims a, c and s, none citing another. Returns
/// (a, c, s).
pub(crate) fn canon(r: &mut Rdy) -> (String, String, String) {
    let w = write(
        r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s0", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$a", "parent": "$s0", "body": "A holds."},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s0", "body": "C stands."},
            {"op": "create", "type": "claim", "id": "$s", "parent": "$s0", "body": "S waits."}
        ]),
    )
    .unwrap();
    land(r, "seed").unwrap();
    let get = |k: &str| w.created[k].clone();
    (get("$a"), get("$c"), get("$s"))
}

/// The edit of a and c that owes s one neighbor confirm with both causes.
pub(crate) fn both_edits(a: &str, c: &str) -> Value {
    json!([
        {"op": "update", "id": a, "body": "A holds firmly."},
        {"op": "update", "id": c, "body": "C stands firm."}
    ])
}

/// The logical id of `subject`'s neighbor confirm with `causes`, as both surfaces show it.
pub(crate) fn group_id(subject: &str, causes: &[&str]) -> String {
    let mut ids: Vec<BlockId> = causes.iter().map(|c| BlockId::parse(c).unwrap()).collect();
    ids.sort();
    let refs: Vec<&BlockId> = ids.iter().collect();
    item_display(&rdy_engine::plan::neighbor_item_id(subject, &refs))
}

fn agent_state(engine: &Arc<Local>) -> McpState {
    let mut st = McpState::new(engine.clone());
    rdy_session(
        &mut st,
        p(json!({"actor": "agent:qa", "role": "writer", "run": "w"})),
    )
    .unwrap();
    st
}

fn plan(st: &mut McpState, args: Value) -> Result<Value, RdyError> {
    rdy_plan(st, p(args))
}

fn reopen(dir: &Path, st: McpState, engine: Arc<Local>) -> Rdy {
    drop(st);
    Arc::try_unwrap(engine)
        .unwrap_or_else(|_| panic!("one engine"))
        .close()
        .unwrap();
    Rdy::open(dir).unwrap()
}

#[test]
fn r614_mcp_and_cli_show_and_answer_the_same_group() {
    let (dir, mut r) = project();
    let (a, c, s) = canon(&mut r);
    write_cited_as(
        &mut r,
        &as_agent("agent:qa", "w"),
        "w",
        both_edits(&a, &c),
        None,
    )
    .unwrap();
    let engine = Arc::new(Local::new(r));
    let mut st = agent_state(&engine);

    // one row for s, with both causes in id order
    let read = plan(&mut st, json!({"view": "w"})).unwrap();
    let rows = read["items"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{read:#}");
    let mut causes = vec![a.clone(), c.clone()];
    causes.sort();
    let item = group_id(&s, &[&a, &c]);
    assert_eq!(
        rows[0],
        json!({"id": item, "kind": "confirm", "subject": s, "cause": causes[0],
               "causes": causes, "edge": "neighbor", "state": "open"})
    );
    // a confirm needs a reason; the refusal names the item
    let e = plan(
        &mut st,
        json!({"view": "w", "answers": [{"item": item, "act": "confirm"}]}),
    )
    .unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e}");
    assert_eq!(
        e.message,
        format!("plan item {item} for {s} (confirm, open) needs a reason of 1 to 2000 characters")
    );
    // one answer closes it
    let answered = plan(
        &mut st,
        json!({"view": "w", "answers": [{"item": item, "act": "confirm", "reason": "S still holds"}]}),
    )
    .unwrap();
    let row = &answered["items"][0];
    assert_eq!(
        (&row["id"], &row["state"], &row["answer"]["reason"]),
        (&json!(item), &json!("closed"), &json!("S still holds"))
    );
    assert_eq!(row["causes"], json!(causes));
    // the proposal's plan carries the same group, closed
    let proposed = rdy_propose(
        &mut st,
        p(json!({"view": "w", "title": "w", "summary": "a and c firm up"})),
    )
    .unwrap_or_else(|e| panic!("rdy_propose: {e}"));
    let pref = proposed["ref"].as_str().unwrap().to_string();
    let pv = plan(&mut st, json!({"proposal": pref})).unwrap();
    assert_eq!(pv["items"], answered["items"], "{pv:#}");

    // land it, then read the seal over MCP: the same group, confirmed
    let mut r = reopen(dir.path(), st, engine);
    let landing = land(&mut r, "w").unwrap();
    let engine = Arc::new(Local::new(r));
    let mut st = agent_state(&engine);
    let sealed = plan(&mut st, json!({"landing": landing})).unwrap();
    assert_eq!(
        sealed["items"],
        json!([{"id": item, "kind": "confirm", "subject": s, "cause": causes[0],
                "causes": causes, "edge": "neighbor", "outcome": "confirmed"}]),
        "{sealed:#}"
    );
    assert_eq!(
        sealed["counts"]["by_kind"]["confirm"],
        json!({"open": 0, "closed": 1, "deferred": 0})
    );
}
