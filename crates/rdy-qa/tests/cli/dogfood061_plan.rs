//! One neighbor confirm per subject on the command line (D-TQ304): `rdy plan` shows a subject's
//! neighbor confirm once, naming every changed cause, `rdy plan confirm` answers the group, and
//! the landing seals what `rdy_plan` reads for a project of the same shape.
use rdy_engine::Rdy;
use rdy_engine::engine::Local;
use rdy_mcp::tools::{McpState, rdy_plan, rdy_session};
use rdy_model::BlockId;
use rdy_model::plan::item_display;
use rdy_qa::daemon::Served;
use rdy_qa::edit_loop::write_cited_as;
use rdy_qa::fixtures::{as_agent, land, project, write, writer};
use serde_json::{Value, json};
use std::sync::Arc;

/// Canon: doc `spec` with section `Rules` and claims a, c and s, none citing another; then the
/// view `w` edits a and c as `by`, so s owes one neighbor confirm with both causes. Returns
/// (a, c, s).
fn world(r: &mut Rdy, by: &rdy_engine::Session) -> (String, String, String) {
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
    let (a, c, s) = (get("$a"), get("$c"), get("$s"));
    write_cited_as(
        r,
        by,
        "w",
        json!([
            {"op": "update", "id": a, "body": "A holds firmly."},
            {"op": "update", "id": c, "body": "C stands firm."}
        ]),
        None,
    )
    .unwrap();
    (a, c, s)
}

fn group_id(subject: &str, causes: &[&str]) -> String {
    let mut ids: Vec<BlockId> = causes.iter().map(|c| BlockId::parse(c).unwrap()).collect();
    ids.sort();
    let refs: Vec<&BlockId> = ids.iter().collect();
    item_display(&rdy_engine::plan::neighbor_item_id(subject, &refs))
}

fn text_of(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim_end().to_string()
}

/// What two projects of the same shape agree on: each row's kind, edge, state or outcome,
/// answer and cause count. Block ids differ between projects, so ids stay out.
fn shape(v: &Value) -> Vec<String> {
    let mut rows: Vec<String> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            format!(
                "{} {} {} {} {} {} {}",
                i["kind"],
                i["edge"],
                i["state"],
                i["outcome"],
                i["answer"]["act"],
                i["answer"]["reason"],
                i["causes"].as_array().map_or(0, Vec::len)
            )
        })
        .collect();
    rows.sort();
    rows
}

#[test]
fn r614_mcp_and_cli_show_and_answer_the_same_group() {
    // the CLI, on a served project
    let s = Served::new();
    let mut r = Rdy::open(s.dir.path()).unwrap();
    let (a, c, sub) = world(&mut r, &writer());
    r.close().unwrap();
    let mut causes = vec![a.clone(), c.clone()];
    causes.sort();
    let item = group_id(&sub, &[&a, &c]);
    let (ok, read) = s.json(&["--json", "plan", "--view", "w"]);
    assert!(ok, "{read}");
    assert_eq!(
        read["items"],
        json!([{"id": item, "kind": "confirm", "subject": sub, "cause": causes[0],
                "causes": causes, "edge": "neighbor", "state": "open"}]),
        "{read:#}"
    );
    // the text names both causes on the one row
    let out = s.rdy(&["plan", "--view", "w"]);
    assert!(out.status.success(), "{out:?}");
    let text = text_of(&out);
    let line = format!(
        "{item} confirm {sub}: open (causes: {}, {})",
        causes[0], causes[1]
    );
    assert_eq!(text.lines().next(), Some(line.as_str()), "{text}");
    // a missing reason names the item
    let out = s.rdy(&["plan", "confirm", &item, "--view", "w"]);
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!(
            "plan item {item} for {sub} (confirm, open) needs a reason of 1 to 2000 characters"
        )),
        "{err}"
    );
    // one answer closes it
    let out = s.rdy(&[
        "plan",
        "confirm",
        &item,
        "--reason",
        "S still holds",
        "--view",
        "w",
    ]);
    assert!(out.status.success(), "{out:?}");
    let (_, via_cli) = s.json(&["--json", "plan", "--view", "w"]);
    let row = &via_cli["items"][0];
    assert_eq!(
        (&row["state"], &row["answer"]["reason"], &row["causes"]),
        (&json!("closed"), &json!("S still holds"), &json!(causes))
    );
    let (ok, proposed) = s.json(&[
        "--json",
        "propose",
        "--title",
        "w",
        "--summary",
        "a and c firm up",
        "--view",
        "w",
    ]);
    assert!(ok, "{proposed}");
    s.stop();
    // land it, then read the seal on the command line
    let mut r = Rdy::open(s.dir.path()).unwrap();
    let landing = land(&mut r, "w").unwrap();
    r.close().unwrap();
    let (ok, sealed_cli) = s.json(&["--json", "plan", "--landing", &landing]);
    assert!(ok, "{sealed_cli}");
    assert_eq!(
        sealed_cli["items"],
        json!([{"id": item, "kind": "confirm", "subject": sub, "cause": causes[0],
                "causes": causes, "edge": "neighbor", "outcome": "confirmed"}]),
        "{sealed_cli:#}"
    );
    let out = s.rdy(&["plan", "--landing", &landing]);
    assert!(out.status.success(), "{out:?}");
    let line = format!(
        "{item} confirm {sub}: confirmed (causes: {}, {})",
        causes[0], causes[1]
    );
    assert_eq!(text_of(&out).lines().next(), Some(line.as_str()));
    s.stop();

    // the tool, on a project of the same shape: the same rows before and after the landing
    let (dir, mut r) = project();
    world(&mut r, &as_agent("agent:qa", "w"));
    let engine = Arc::new(Local::new(r));
    let mut st = McpState::new(engine.clone());
    rdy_session(
        &mut st,
        serde_json::from_value(json!({"actor": "agent:qa", "role": "writer", "run": "w"})).unwrap(),
    )
    .unwrap();
    let mcp_read = rdy_plan(
        &mut st,
        serde_json::from_value(json!({"view": "w"})).unwrap(),
    )
    .unwrap();
    assert_eq!(shape(&mcp_read), shape(&read));
    let ids: Vec<&str> = mcp_read["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    let via_mcp = rdy_plan(
        &mut st,
        serde_json::from_value(json!({"view": "w", "answers": [
            {"item": ids[0], "act": "confirm", "reason": "S still holds"}]}))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(shape(&via_mcp), shape(&via_cli));
    drop(st);
    Arc::try_unwrap(engine)
        .unwrap_or_else(|_| panic!("one engine"))
        .close()
        .unwrap();
    let mut r = Rdy::open(dir.path()).unwrap();
    let landing = land(&mut r, "w").unwrap();
    let engine = Arc::new(Local::new(r));
    let mut st = McpState::new(engine.clone());
    rdy_session(
        &mut st,
        serde_json::from_value(json!({"actor": "agent:qa", "role": "reader", "run": "w"})).unwrap(),
    )
    .unwrap();
    let sealed_mcp = rdy_plan(
        &mut st,
        serde_json::from_value(json!({"landing": landing})).unwrap(),
    )
    .unwrap();
    assert_eq!(shape(&sealed_mcp), shape(&sealed_cli));
    assert_eq!(sealed_mcp["counts"], sealed_cli["counts"]);
}
