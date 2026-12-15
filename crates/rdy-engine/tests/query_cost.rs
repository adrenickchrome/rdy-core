use rdy_engine::filter::{FilterContext, FilterInputs};
use rdy_engine::{E_LIMIT, Materialized};
use rdy_graph::Graph;
use rdy_model::{Block, BlockId, CROCKFORD, Link, StateSnapshot};
use rdy_schema::{PackSet, filter, query};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn block(id: &str) -> Block {
    Block {
        id: BlockId::parse(id).unwrap(),
        block_type: "claim".into(),
        parent: None,
        order: id.into(),
        fields: BTreeMap::new(),
        body: "Claim.".into(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

#[test]
fn qly2_scan_where_and_value_stages_charge_each_input_row() {
    let pack = PackSet::with_builtin().resolve("rdy-standard").unwrap();
    let m = Materialized::build(
        StateSnapshot::default(),
        [block("C-AAAAA"), block("C-BBBBB")]
            .into_iter()
            .map(|b| (b.id.clone(), b))
            .collect(),
    );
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
    let q = query::parse(
        "type = claim | where type = claim | select id | sort id | limit 1",
        &pack,
    )
    .unwrap();
    let out = rdy_engine::query_rows::evaluate_rows(&q, &ctx).unwrap();
    assert_eq!(out.steps, 10);
    assert_eq!(out.rows.len(), 1);
    assert_eq!(out.columns, vec!["id"]);
    assert_eq!(out.rows[0].values, vec![serde_json::json!("C-AAAAA")]);
    let _ = filter::parse("type = claim", &pack).unwrap();
}

#[test]
fn qly2_cap_failure_precedes_all_partial_results() {
    let blocks = fanout(501);
    with_blocks(
        blocks.clone(),
        "type = claim | follow out describes",
        |result| {
            assert_eq!(result.unwrap().rows.len(), 500);
        },
    );
    with_blocks(
        blocks,
        "type = claim | follow out describes | follow out describes | limit 1",
        |result| {
            let err = result.expect_err("a later stage must not return even partial rows");
            assert_eq!(err.code, E_LIMIT);
            assert_eq!(
                err.message,
                "query holds more than 250000 rows after stage 3"
            );
        },
    );
}

fn id(n: usize) -> String {
    let digits: String = (0..5)
        .rev()
        .map(|shift| CROCKFORD[(n >> (shift * 5)) & 31] as char)
        .collect();
    format!("C-{digits}")
}

fn with_blocks<T>(
    blocks: Vec<Block>,
    text: &str,
    f: impl FnOnce(Result<rdy_engine::RowResult, rdy_engine::RdyError>) -> T,
) -> T {
    let pack = PackSet::with_builtin().resolve("rdy-standard").unwrap();
    let m = Materialized::build(
        StateSnapshot::default(),
        blocks.into_iter().map(|b| (b.id.clone(), b)).collect(),
    );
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
    let q = query::parse(text, &pack).unwrap();
    f(rdy_engine::evaluate_rows(&q, &ctx))
}

fn linked() -> Vec<Block> {
    let mut blocks = vec![block("C-AAAAA"), block("C-BBBBB"), block("C-CCCCC")];
    let target = blocks[1].id.clone();
    blocks[0].links.insert(
        "describes".into(),
        vec![
            Link {
                target: target.clone(),
                part: None,
            },
            Link { target, part: None },
        ],
    );
    blocks
}

fn fanout(targets: usize) -> Vec<Block> {
    let hub = BlockId::parse(&id(500)).unwrap();
    let mut blocks: Vec<_> = (0..500)
        .map(|n| {
            let mut b = block(&id(n));
            b.links.insert(
                "describes".into(),
                vec![Link {
                    target: hub.clone(),
                    part: None,
                }],
            );
            b
        })
        .collect();
    let mut center = block(hub.as_str());
    center.block_type = "prose".into();
    center.links.insert(
        "describes".into(),
        (0..targets)
            .map(|n| Link {
                target: BlockId::parse(&id(501 + n)).unwrap(),
                part: None,
            })
            .collect(),
    );
    blocks.push(center);
    blocks.extend((0..targets).map(|n| {
        let mut b = block(&id(501 + n));
        b.block_type = "prose".into();
        b
    }));
    blocks
}

#[test]
fn qly2_link_tests_charge_whole_degree_and_cache_outer_answers() {
    with_blocks(
        linked(),
        "id = C-AAAAA and out describes | where out describes | where out describes",
        |result| {
            let result = result.unwrap();
            assert_eq!(result.steps, 7); // scan 3, degree 2 once, two where rows
            assert_eq!(result.rows.len(), 1);
        },
    );
}

#[test]
fn qly2_short_circuit_and_nested_cache_steps_are_exact() {
    with_blocks(
        linked(),
        "id = C-AAAAA and out describes (type = claim) | where out describes (type = claim)",
        |result| {
            let result = result.unwrap();
            assert_eq!(result.steps, 6); // 3 scanned, 2 edges, one where; inner test adds zero
        },
    );
    with_blocks(linked(), "id = C-AAAAA or out describes", |result| {
        assert_eq!(result.unwrap().steps, 3); // the true left branch skips the link
    });
}

#[test]
fn qly2_follow_charges_each_walk_degree_and_each_output() {
    with_blocks(linked(), "id = C-AAAAA | follow out describes", |result| {
        let result = result.unwrap();
        assert_eq!(result.steps, 6); // 3 scanned, 2 parallel edges, 1 unique output
        assert_eq!(result.rows.len(), 1);
    });
}

#[test]
fn qly2_steps_at_and_past_4000000() {
    let mut budget = rdy_engine::QueryBudget::default();
    budget.charge(4_000_000, 1).unwrap();
    assert_eq!(budget.steps, 4_000_000);
    let err = budget.charge(1, 2).unwrap_err();
    assert_eq!(err.code, E_LIMIT);
    assert_eq!(
        err.message,
        "query used all of its 4000000 steps at stage 2"
    );
    assert_eq!(budget.steps, 4_000_000);
    let blocks: Vec<_> = (0..250_000).map(|n| block(&id(n))).collect();
    let text = format!("type = claim{}", " | sort id".repeat(15));
    with_blocks(blocks, &text, |result| {
        let result = result.unwrap();
        assert_eq!(result.steps, 4_000_000);
        assert_eq!(result.rows.len(), 250_000);
    });
    let blocks: Vec<_> = (0..250_000).map(|n| block(&id(n))).collect();
    with_blocks(blocks, &format!("{text} | sort id"), |result| {
        let err = result.unwrap_err();
        assert_eq!(err.code, E_LIMIT);
        assert_eq!(
            err.message,
            "query used all of its 4000000 steps at stage 17"
        );
    });
    let text = format!(
        "type = claim | follow out describes | follow out describes{} | limit 247999 | sort id",
        " | sort id".repeat(12)
    );
    with_blocks(fanout(500), &text, |result| {
        let result = result.unwrap();
        assert_eq!(result.steps, 4_000_000);
        assert_eq!(result.rows.len(), 247_999);
    });
    with_blocks(
        fanout(500),
        &text.replace("limit 247999", "limit 248000"),
        |result| {
            let err = result.unwrap_err();
            assert_eq!(err.code, E_LIMIT);
            assert_eq!(
                err.message,
                "query used all of its 4000000 steps at stage 17"
            );
        },
    );
}

#[test]
fn qly2_rows_at_and_past_250000() {
    let budget = rdy_engine::QueryBudget::default();
    budget.rows(250_000, 1).unwrap();
    let err = budget.rows(250_001, 1).unwrap_err();
    assert_eq!(err.code, E_LIMIT);
    assert_eq!(
        err.message,
        "query holds more than 250000 rows after stage 1"
    );
    let blocks: Vec<_> = (0..250_000).map(|n| block(&id(n))).collect();
    with_blocks(blocks, "type = claim | count", |result| {
        let result = result.unwrap();
        assert_eq!(result.steps, 500_000);
        assert_eq!(result.rows[0].values, vec![serde_json::json!(250_000)]);
    });
    let blocks: Vec<_> = (0..250_001).map(|n| block(&id(n))).collect();
    with_blocks(blocks, "type = claim | limit 1", |result| {
        let err = result.unwrap_err();
        assert_eq!(err.code, E_LIMIT);
        assert_eq!(
            err.message,
            "query holds more than 250000 rows after stage 1"
        );
    });
    with_blocks(
        fanout(500),
        "type = claim | follow out describes | follow out describes",
        |result| {
            assert_eq!(result.unwrap().rows.len(), 250_000);
        },
    );
    with_blocks(
        fanout(501),
        "type = claim | follow out describes | follow out describes | limit 1",
        |result| {
            let err = result.unwrap_err();
            assert_eq!(err.code, E_LIMIT);
            assert_eq!(
                err.message,
                "query holds more than 250000 rows after stage 3"
            );
        },
    );
}
