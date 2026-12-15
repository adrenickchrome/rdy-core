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
    let (_dir, mut rdy, a, _) = sample();
    let first = land(&mut rdy, "work").unwrap();
    write(
        &mut rdy,
        "next",
        json!([
            {"op":"create","type":"doc","fields":{"name":"next","title":"Next","doc_type":"page"}}
        ]),
    )
    .unwrap();
    land(&mut rdy, "next").unwrap();
    write(&mut rdy, "proposal", json!([
        {"op":"create","type":"doc","fields":{"name":"proposal","title":"Proposal","doc_type":"page"}}
    ])).unwrap();
    let proposal = rdy
        .propose(
            &writer(),
            "proposal",
            "Proposal",
            Some(rdy_qa::intake::TEST_SUMMARY),
        )
        .unwrap();
    let pref = rdy.resolve_proposal(&proposal.id).unwrap();
    let state = rdy.read();
    let past = state.resolve_scope(&format!("landing:{first}")).unwrap();
    let proposed = state.resolve_scope(&format!("proposal:{pref}")).unwrap();
    assert!(matches!(past, Scope::At(_)));
    assert!(matches!(proposed, Scope::Proposal(_)));
    let filter = query::parse("coverage >= 0", state.pack()).unwrap();
    let column = query::parse(&format!("id = {a} | select coverage"), state.pack()).unwrap();
    for (scope, message, fix) in [
        (
            past,
            format!("coverage is computed for the current state only, not at landing:{first}"),
            "ask for canon or a view; coverage over time is not part of rdy core",
        ),
        (
            proposed,
            format!(
                "coverage is computed for canon and views, not for proposal:{}",
                pref.version.short()
            ),
            "ask for the proposal's view, or canon",
        ),
    ] {
        for parsed in [&filter, &column] {
            let err = state.evaluate_query_rows(&scope, parsed).unwrap_err();
            assert_eq!(err.code, rdy_engine::E_BAD_INPUT);
            assert_eq!(err.message, message);
            assert_eq!(err.fix, fix);
        }
    }
    assert!(
        !state
            .evaluate_query_rows(&Scope::Canon, &filter)
            .unwrap()
            .rows
            .is_empty()
    );
    let current = state.evaluate_query_rows(&Scope::Canon, &column).unwrap();
    assert_eq!(current.rows.len(), 1);
    assert!(current.rows[0].values[0].is_number());
}
#[test]
fn qly2_tension_matches_the_legacy_now_read() {
    let (_dir, mut rdy) = project();
    let spec = rdy_qa::edit_loop::spec_doc(&mut rdy);
    rdy_qa::tensions::put(
        &mut rdy,
        "a",
        rdy_qa::tensions::upd(&spec.a, "Shared word: alpha."),
    );
    rdy_qa::tensions::put(
        &mut rdy,
        "b",
        rdy_qa::tensions::upd(&spec.a, "Shared word: beta."),
    );
    let tension = rdy_qa::tensions::one(&rdy, rdy_engine::tensions::TensionKind::EditCollision);
    assert!(tension.blocks().contains(&spec.a));
    let state = rdy.read();
    let scope = Scope::View("a".into());
    let parsed = query::parse("tension = true", state.pack()).unwrap();
    let result = state.evaluate_query_rows(&scope, &parsed).unwrap();
    let legacy = state.query(&scope, "tension = true").unwrap();
    assert_eq!(
        legacy
            .matches
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        [spec.a.as_str()]
    );
    assert_eq!(
        result
            .rows
            .iter()
            .map(|r| r.values[0].as_str().unwrap())
            .collect::<Vec<_>>(),
        [spec.a.as_str()]
    );
    let projected = query::parse(
        &format!("id = {} | select id tension", spec.a),
        state.pack(),
    )
    .unwrap();
    assert_eq!(
        state.evaluate_query_rows(&scope, &projected).unwrap().rows[0].values,
        vec![json!(spec.a.to_string()), json!(true)]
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

#[test]
fn qly3_each_stage_matches_its_rows_and_steps_golden() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    rdy_engine::load::load(
        &root.join("fixtures/query/m5c-store-v1.rdydump"),
        dir.path(),
    )
    .unwrap();
    let rdy = Rdy::open(dir.path()).unwrap();
    let scope = Scope::View("work".into());
    for (name, query) in [
        ("where", "type = claim | where type = claim"),
        (
            "follow",
            "type = claim | follow out describes | select start.id id depth via",
        ),
        (
            "select",
            "type = claim | select fields.text fields.neg fields.max fields.list fields.obj fields.flag fields.missing",
        ),
        ("count", "type = claim | count"),
        ("count-by", "type = claim | count by summary"),
        ("distinct", "type = claim | select key | distinct"),
        (
            "sort",
            "type = claim | select id summary | sort summary desc",
        ),
        ("limit", "type = decision | limit 1"),
    ] {
        let actual = if name == "select" {
            rich_values_golden_row(query)
        } else if name == "limit" {
            let empty = rdy.read().query_rows(&scope, query).unwrap();
            let truncated = rdy
                .read()
                .query_rows(&scope, "type = claim | limit 1")
                .unwrap();
            json!({
                "empty": {"columns": empty.columns, "rows": empty.rows, "total": empty.total, "steps": empty.steps},
                "truncated": {"columns": truncated.columns, "rows": truncated.rows, "total": truncated.total, "steps": truncated.steps}
            })
        } else {
            let reply = rdy.read().query_rows(&scope, query).unwrap();
            json!({"columns":reply.columns,"rows":reply.rows,"total":reply.total,"steps":reply.steps})
        };
        let golden = root.join(format!("tests/golden/query-m5c/{name}.json"));
        let expected: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&golden).unwrap()).unwrap();
        assert_eq!(
            actual,
            expected,
            "{name}: {}",
            serde_json::to_string(&actual).unwrap()
        );
    }
}

/// Synthetic authored facts cover kinds the released two-row dump does not contain.
fn rich_values_golden_row(text: &str) -> serde_json::Value {
    use rdy_engine::Materialized;
    use rdy_engine::filter::{FilterContext, FilterInputs};
    use rdy_graph::Graph;
    use rdy_model::{Block, BlockId, FieldValue, StateSnapshot};
    use rdy_schema::PackSet;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    let fields = BTreeMap::from([
        ("text".into(), FieldValue::Str("雪é\n\u{0001}\t".into())),
        ("neg".into(), FieldValue::Int(i64::MIN)),
        ("max".into(), FieldValue::Int(i64::MAX)),
        (
            "list".into(),
            FieldValue::List(vec![
                FieldValue::Int(-7),
                FieldValue::Bool(false),
                FieldValue::Null,
            ]),
        ),
        (
            "obj".into(),
            FieldValue::Map(BTreeMap::from([
                (
                    "z".into(),
                    FieldValue::List(vec![FieldValue::Str("é".into()), FieldValue::Int(2)]),
                ),
                ("a".into(), FieldValue::Str("\u{000b}".into())),
            ])),
        ),
        ("flag".into(), FieldValue::Bool(true)),
    ]);
    let id = BlockId::parse("C-AAAAA").unwrap();
    let block = Block {
        id: id.clone(),
        block_type: "claim".into(),
        parent: None,
        order: "a".into(),
        fields,
        body: "Value.".into(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    };
    let pack = PackSet::with_builtin().resolve("rdy-standard").unwrap();
    let m = Materialized::build(StateSnapshot::default(), BTreeMap::from([(id, block)]));
    let graph = Graph::build_with(m.iter(), Arc::new(pack.tracking()));
    let areas = pack.area_matcher();
    let empty = BTreeSet::new();
    let scores = BTreeMap::new();
    let ctx = FilterContext::from_parts(FilterInputs {
        pack: &pack,
        m: &m,
        graph: &graph,
        areas: &areas,
        suspects: &empty,
        tensions: &empty,
        coverage: &scores,
    });
    let parsed = query::parse(text, &pack).unwrap();
    let result = rdy_engine::evaluate_rows(&parsed, &ctx).unwrap();
    let serialized_rows =
        serde_json::to_string(&result.rows.iter().map(|r| &r.values).collect::<Vec<_>>()).unwrap();
    let rows: serde_json::Value = serde_json::from_str(&serialized_rows).unwrap();
    json!({"columns":result.columns,"rows":rows,"total":result.rows.len(),"steps":result.steps,"serialized_rows":serialized_rows})
}
