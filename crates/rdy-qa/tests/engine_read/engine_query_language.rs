//! Query stages run on a single captured scope and agree with legacy filter reads.
use rdy_engine::{Rdy, Scope};
use rdy_qa::fixtures::*;
use rdy_schema::query;
use serde_json::json;

fn sample() -> (tempfile::TempDir, Rdy, String, String) {
    let (dir, mut rdy) = project();
    let created = write(&mut rdy, "work", json!([
        {"op":"create","type":"doc","id":"$doc","fields":{"name":"doc","title":"Doc","doc_type":"page"}},
        {"op":"create","type":"claim","id":"$b","parent":"$doc","body":"B."},
        {"op":"create","type":"claim","id":"$a","parent":"$doc","body":"A.","links":{"describes":[{"target":"$b"}]}}
    ])).unwrap();
    (
        dir,
        rdy,
        created.created["$a"].clone(),
        created.created["$b"].clone(),
    )
}
fn run(rdy: &Rdy, text: &str) -> rdy_engine::RowResult {
    let state = rdy.read();
    let parsed = query::parse(text, state.pack()).unwrap();
    state
        .evaluate_query_rows(&Scope::View("work".into()), &parsed)
        .unwrap()
}

#[test]
fn qly2_every_existing_filter_keeps_blocks_order_and_values() {
    let (_dir, rdy, a, b) = sample();
    let rows = run(&rdy, "type = claim");
    let legacy = rdy
        .read()
        .query(&Scope::View("work".into()), "type = claim")
        .unwrap();
    assert_eq!(
        rows.rows
            .iter()
            .map(|r| r.values[0].as_str().unwrap())
            .collect::<Vec<_>>(),
        [b.as_str(), a.as_str()]
    );
    assert_eq!(
        rows.rows
            .iter()
            .map(|r| r.values[0].as_str().unwrap())
            .collect::<Vec<_>>(),
        legacy
            .matches
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>()
    );
}
#[test]
fn qly2_columns_match_filter_values_and_m5b_accessors() {
    let (_dir, rdy, a, _) = sample();
    let rows = run(
        &rdy,
        &format!(
            "id = {a} | select id key path lifecycle status coverage planned since fields.absent depth via"
        ),
    );
    assert_eq!(rows.rows.len(), 1);
    let values = &rows.rows[0].values;
    assert_eq!(values[0], json!(a));
    for i in [1, 3, 4, 7] {
        assert_eq!(values[i], json!(null));
    }
    assert!(values[5].as_u64().is_some());
    assert!(values[6].is_boolean());
    assert_eq!(values[8], json!(null));
    assert_eq!(values[9], json!(0));
    assert_eq!(values[10], json!([]));
}
#[test]
fn qly2_follow_keeps_scope_edges_contains_and_parallel_edges() {
    let (_dir, rdy, a, b) = sample();
    let rows = run(
        &rdy,
        &format!("id = {a} | follow out describes | select start.id id depth via"),
    );
    assert_eq!(rows.steps, 6); // three scanned, one eligible edge, one emitted row, one projection
    assert_eq!(
        rows.rows[0].values,
        vec![json!(a), json!(b), json!(1), json!([])]
    );
}
#[test]
fn qly2_follow_cycles_minimum_depth_and_via_match_the_ruling() {
    let (_dir, rdy, a, b) = sample();
    let rows = run(
        &rdy,
        &format!("id = {a} | follow out describes 1..3 | select id depth via"),
    );
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0].values, vec![json!(b), json!(1), json!([])]);
}
#[test]
fn qly2_cycle_and_captured_snapshot_stay_bounded() {
    let (_dir, mut rdy, a, b) = sample();
    let before = rdy.read();
    let from_b = format!("id = {b} | follow out describes 1..3");
    let parsed = query::parse(&from_b, before.pack()).unwrap();
    let scope = Scope::View("work".into());
    assert!(
        before
            .evaluate_query_rows(&scope, &parsed)
            .unwrap()
            .rows
            .is_empty()
    );
    write(
        &mut rdy,
        "work",
        json!([
            {"op": "update", "id": b, "links": {"describes": [a]}}
        ]),
    )
    .unwrap();
    assert!(
        before
            .evaluate_query_rows(&scope, &parsed)
            .unwrap()
            .rows
            .is_empty()
    );
    assert_eq!(run(&rdy, &from_b).rows.len(), 1);
    let cycle = run(
        &rdy,
        &format!("id = {a} | follow out describes 1..3 | select id depth"),
    );
    assert_eq!(cycle.rows.len(), 1);
    assert_eq!(cycle.rows[0].values, vec![json!(b), json!(1)]);
}
#[test]
fn qly2_one_snapshot_serves_every_stage_and_no_query_writes() {
    let (_dir, rdy, a, _) = sample();
    let state = rdy.read();
    let parsed = query::parse(
        &format!("id = {a} | where type = claim | count"),
        state.pack(),
    )
    .unwrap();
    let before = state
        .query(&Scope::View("work".into()), "type = claim")
        .unwrap();
    let result = state
        .evaluate_query_rows(&Scope::View("work".into()), &parsed)
        .unwrap();
    assert_eq!(result.rows[0].values, vec![json!(1)]);
    assert_eq!(
        state
            .query(&Scope::View("work".into()), "type = claim")
            .unwrap()
            .matches,
        before.matches
    );
}
#[test]
fn qly2_coverage_columns_and_filters_share_scope_refusals() {
    let (_dir, rdy, _, _) = sample();
    let state = rdy.read();
    let scope = Scope::Canon;
    let filter = query::parse("coverage >= 0", state.pack()).unwrap();
    let column = query::parse("type = claim | select coverage", state.pack()).unwrap();
    assert_eq!(
        state
            .evaluate_query_rows(&scope, &filter)
            .err()
            .map(|e| e.code),
        state
            .evaluate_query_rows(&scope, &column)
            .err()
            .map(|e| e.code)
    );
}
#[test]
fn qly2_tension_matches_the_legacy_now_read() {
    let (_dir, rdy, _, _) = sample();
    let state = rdy.read();
    let scope = Scope::View("work".into());
    let parsed = query::parse("tension = true", state.pack()).unwrap();
    let result = state.evaluate_query_rows(&scope, &parsed).unwrap();
    assert_eq!(
        result.rows.len(),
        state.query(&scope, "tension = true").unwrap().total
    );
}

#[test]
fn qly2_portable_dump_loads_and_keeps_logical_rows() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/query/m5c-store-v1.rdydump");
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/query/m5c-input-v1.json"),
        )
        .unwrap(),
    )
    .unwrap();
    use sha2::Digest;
    assert_eq!(
        format!(
            "{:x}",
            sha2::Sha256::digest(std::fs::read(&fixture).unwrap())
        ),
        manifest["dump_sha256"]
    );
    rdy_engine::load::load(&fixture, dir.path()).unwrap();
    let rdy = Rdy::open(dir.path()).unwrap();
    let rows = run(&rdy, "type = claim | select id type summary");
    assert_eq!(rows.rows.len(), 2);
    let values: Vec<_> = rows.rows.iter().map(|r| &r.values).collect();
    let logical = rdy_model::Hash::of(&serde_json::to_vec(&values).unwrap());
    assert_eq!(logical.to_string(), manifest["logical_content_blake3"]);
    assert_eq!(
        values
            .iter()
            .map(|row| row[0].as_str().unwrap())
            .collect::<Vec<_>>(),
        manifest["ids_in_reading_order"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect::<Vec<_>>()
    );
}

fn fanout_id(n: usize) -> String {
    let digits: String = (0..5)
        .rev()
        .map(|shift| rdy_model::CROCKFORD[(n >> (shift * 5)) & 31] as char)
        .collect();
    format!("c-{digits}")
}

fn prose_id(n: usize) -> String {
    fanout_id(n).replacen("c-", "p-", 1)
}

fn stored_fanout(targets: usize) -> (tempfile::TempDir, Rdy) {
    let (dir, mut rdy) = project();
    let mut ops = vec![
        json!({"op":"create", "type":"doc", "id":"$d", "fields":{"name":"fanout", "title":"Fanout", "doc_type":"page"}}),
        json!({"op":"create", "type":"section", "id":"$s", "parent":"$d", "fields":{"title":"Fanout"}}),
    ];
    for n in 0..targets {
        ops.push(json!({"op":"create", "type":"prose", "id":prose_id(501+n), "parent":"$s", "body":"Target."}));
    }
    let hub = prose_id(500);
    ops.push(json!({"op":"create", "type":"prose", "id":hub, "parent":"$s",
        "body":"Hub.", "links":{"describes":(0..targets).map(|n| prose_id(501+n)).collect::<Vec<_>>()}}));
    for n in 0..500 {
        ops.push(
            json!({"op":"create", "type":"claim", "id":fanout_id(n), "parent":"$s",
            "body":"Start.", "links":{"describes":[hub]}}),
        );
    }
    write(&mut rdy, "work", serde_json::Value::Array(ops)).unwrap();
    (dir, rdy)
}

#[test]
fn qly2_store_backed_fanout_reaches_exact_caps_and_refuses_next_row_or_step() {
    let (_dir, rdy) = stored_fanout(500);
    let query = "type = claim | follow out describes | follow out describes";
    assert_eq!(run(&rdy, query).rows.len(), 250_000);
    // The store's doc and section add two scan steps to the pure 1,001-block recipe.
    let text = format!(
        "{query}{} | limit 247997 | sort id",
        " | sort id".repeat(12)
    );
    let result = run(&rdy, &text);
    assert_eq!(result.steps, 4_000_000);
    assert_eq!(result.rows.len(), 247_997);
    let state = rdy.read();
    let scope = Scope::View("work".into());
    let parsed = query::parse(&text.replace("limit 247997", "limit 247998"), state.pack()).unwrap();
    let err = state.evaluate_query_rows(&scope, &parsed).unwrap_err();
    assert_eq!(err.code, rdy_engine::E_LIMIT);
    assert_eq!(
        err.message,
        "query used all of its 4000000 steps at stage 17"
    );

    let (_dir, rdy) = stored_fanout(501);
    let state = rdy.read();
    let parsed = query::parse(&format!("{query} | limit 1"), state.pack()).unwrap();
    let err = state.evaluate_query_rows(&scope, &parsed).unwrap_err();
    assert_eq!(err.code, rdy_engine::E_LIMIT);
    assert_eq!(
        err.message,
        "query holds more than 250000 rows after stage 3"
    );
}
