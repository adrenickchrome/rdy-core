//! Query row ordering, identity, and whole-row pages.
use rdy_engine::{E_BAD_INPUT, E_LIMIT, E_PAGE_STALE, Rdy, Scope};
use rdy_qa::fixtures::*;
use serde_json::{Value, json};

fn setup() -> (tempfile::TempDir, Rdy, Vec<String>) {
    let (dir, mut rdy) = project();
    let mut ops = json!([
        {"op":"create","type":"doc","id":"$d","fields":{"name":"doc","title":"Doc","doc_type":"page"}},
        {"op":"create","type":"claim","id":"c-00001","parent":"$d","body":"Same."},
        {"op":"create","type":"claim","id":"c-00002","parent":"$d","body":"Same."},
        {"op":"create","type":"claim","id":"c-00003","parent":"$d","body":"Other."}
    ]);
    for n in 0..30 {
        ops.as_array_mut()
            .unwrap()
            .push(json!({"op":"create","type":"claim","id":format!("c-{n:05}" ,n=n+4),"parent":"$d","body":format!("Other {n}.")}));
    }
    write(&mut rdy, "work", ops).unwrap();
    (
        dir,
        rdy,
        ["c-00001", "c-00002", "c-00003"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    )
}
fn page(
    rdy: &Rdy,
    text: &str,
    cursor: Option<&str>,
    tokens: usize,
) -> Result<rdy_engine::QueryRowsReply, rdy_engine::RdyError> {
    rdy.read()
        .query_rows_page(&Scope::View("work".into()), "work", text, cursor, tokens)
}
fn values(reply: &rdy_engine::QueryRowsReply) -> Vec<Vec<Value>> {
    reply.rows.clone()
}
fn cut(rdy: &Rdy, text: &str) -> usize {
    (1..1000)
        .find(|&n| page(rdy, text, None, n).is_ok_and(|p| p.next.is_some()))
        .expect("one row and cursor must fit")
}

#[test]
fn qly3_sort_is_stable_and_null_is_last_both_ways() {
    let (_d, mut r) = project();
    let created = write(
        &mut r,
        "work",
        json!([
            {"op":"create","type":"question","id":"$z","fields":{"title":"Z","prompt":"Z?"}},
            {"op":"create","type":"question","id":"$n1","fields":{"prompt":"Null 1?"}},
            {"op":"create","type":"question","id":"$a1","fields":{"title":"A","prompt":"A 1?"}},
            {"op":"create","type":"question","id":"$a2","fields":{"title":"A","prompt":"A 2?"}},
            {"op":"create","type":"question","id":"$n2","fields":{"prompt":"Null 2?"}}
        ]),
    )
    .unwrap();
    for (direction, expected) in [
        ("asc", ["$a1", "$a2", "$z", "$n1", "$n2"]),
        ("desc", ["$z", "$a1", "$a2", "$n1", "$n2"]),
    ] {
        let result = page(
            &r,
            &format!("type = question | sort fields.title {direction} | select id fields.title"),
            None,
            100_000,
        )
        .unwrap();
        assert_eq!(result.columns, ["id", "fields.title"]);
        assert_eq!(result.total, expected.len());
        assert_eq!(
            result.rows,
            expected
                .iter()
                .map(|label| {
                    vec![
                        json!(created.created[*label]),
                        match *label {
                            "$z" => json!("Z"),
                            "$a1" | "$a2" => json!("A"),
                            _ => Value::Null,
                        },
                    ]
                })
                .collect::<Vec<_>>()
        );
    }
}
#[test]
fn qly3_group_order_and_distinct_first_rows_are_exact() {
    let (_d, r, _) = setup();
    let distinct = page(&r, "type = claim | select key | distinct", None, 100_000).unwrap();
    assert_eq!(distinct.rows, vec![vec![Value::Null]]);
    let counts = page(&r, "type = claim | count by key", None, 100_000).unwrap();
    assert_eq!(counts.rows, vec![vec![Value::Null, json!(33)]]);
}
#[test]
fn qly3_follow_uses_reading_order_and_first_shortest_via() {
    let (_d, mut r) = project();
    let created = write(&mut r, "work", json!([
        {"op":"create","type":"doc","id":"$d","fields":{"name":"walk","title":"Walk","doc_type":"page"}},
        {"op":"create","type":"claim","id":"$start","parent":"$d","body":"Start."},
        {"op":"create","type":"claim","id":"$early","parent":"$d","body":"Early."},
        {"op":"create","type":"claim","id":"$late","parent":"$d","body":"Late."},
        {"op":"create","type":"claim","id":"$target","parent":"$d","body":"Converged."},
        {"op":"create","type":"claim","id":"$direct","parent":"$d","body":"Direct."}
    ])).unwrap();
    write(&mut r, "work", json!([
        {"op":"update","id":created.created["$start"],"links":{"describes":[created.created["$late"],created.created["$early"],created.created["$direct"]]}},
        {"op":"update","id":created.created["$early"],"links":{"describes":[created.created["$target"],created.created["$direct"]]}},
        {"op":"update","id":created.created["$late"],"links":{"describes":[created.created["$target"]]}}
    ])).unwrap();
    let reply = page(
        &r,
        &format!(
            "id = {} | follow out describes 1..2 | select id depth via",
            created.created["$start"]
        ),
        None,
        100_000,
    )
    .unwrap();
    assert_eq!(reply.columns, ["id", "depth", "via"]);
    assert_eq!(reply.total, 4);
    assert_eq!(
        reply.rows,
        [
            vec![json!(created.created["$early"]), json!(1), json!([])],
            vec![json!(created.created["$late"]), json!(1), json!([])],
            vec![json!(created.created["$direct"]), json!(1), json!([])],
            vec![
                json!(created.created["$target"]),
                json!(2),
                json!([created.created["$early"]])
            ],
        ]
    );
}
#[test]
fn qly3_fanout_shares_authored_values_until_the_page_is_emitted() {
    let (_d, mut r) = project();
    let title = "É\n".repeat(4_000);
    let mut ops = vec![
        json!({"op":"create","type":"doc","id":"$d","fields":{"name":"shared","title":"Shared","doc_type":"page"}}),
        json!({"op":"create","type":"question","id":"$target","parent":"$d",
            "fields":{"prompt":"Shared?","title":title}}),
    ];
    for n in 0..24 {
        ops.push(
            json!({"op":"create","type":"claim","id":format!("c-{n:05}"),
            "parent":"$d","body":"Source.","links":{"describes":["$target"]}}),
        );
    }
    write(&mut r, "work", Value::Array(ops)).unwrap();
    let state = r.read();
    let text = "type = claim | follow out describes | select fields.title";
    let query = rdy_schema::query::parse(text, state.pack()).unwrap();
    let result = state
        .evaluate_query_rows(&Scope::View("work".into()), &query)
        .unwrap();
    assert_eq!(result.rows.len(), 24);
    let first = &result.rows[0].values[0];
    for row in &result.rows[1..] {
        assert!(
            std::ptr::eq(&**first, &*row.values[0]),
            "follow rows must share authored JSON"
        );
    }
    let first_page = page(&r, text, None, 4_200).unwrap();
    assert_eq!(first_page.rows.len(), 1);
    assert_eq!(first_page.rows[0], vec![json!(title)]);
    assert!(first_page.next.is_some());
}
#[test]
fn qly3_unchanged_scope_pages_keep_columns_total_steps_and_whole_rows() {
    let (_d, r, _) = setup();
    let whole = page(&r, "type = claim | select id summary", None, 100_000).unwrap();
    let mut joined = vec![];
    let mut cursor = None;
    loop {
        let p = page(
            &r,
            "type = claim | select id summary",
            cursor.as_deref(),
            55,
        )
        .unwrap();
        assert_eq!(p.columns, whole.columns);
        assert_eq!(p.total, whole.total);
        assert_eq!(p.steps, whole.steps);
        assert!(!p.rows.is_empty());
        joined.extend(values(&p));
        if p.next.is_none() {
            break;
        }
        cursor = p.next;
    }
    assert_eq!(joined, whole.rows);
}
#[test]
fn qly3_page_fits_exactly_at_the_json_byte_budget() {
    let (_d, r, _) = setup();
    let whole = page(&r, "type = claim | select id", None, 100_000).unwrap();
    let exact = serde_json::to_vec(&whole).unwrap().len() / 4;
    assert_eq!(
        page(&r, "type = claim | select id", None, exact).unwrap(),
        whole
    );
}
#[test]
fn qly3_empty_metadata_and_one_row_budget_refusals_are_exact() {
    let (_d, r, _) = setup();
    let e = page(&r, "type = claim | select id", None, 1).unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_LIMIT,
            "the token budget cannot hold the reply metadata",
            "increase max_tokens"
        )
    );
    let e = page(
        &r,
        "type = claim | select id",
        None,
        cut(&r, "type = claim | select id") - 1,
    )
    .unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_LIMIT,
            "the token budget cannot hold one row",
            "increase max_tokens"
        )
    );
    let empty = page(&r, "type = decision | select id", None, 100_000).unwrap();
    assert_eq!(empty.columns, ["id"]);
    assert!(empty.rows.is_empty());
    assert_eq!(empty.total, 0);
    assert_eq!(empty.steps, 34);
    assert_eq!(empty.next, None);
}
#[test]
fn qly3_cursor_ignores_display_edits_but_tracks_row_identity() {
    let (_d, mut r, ids) = setup();
    let text = "type = claim | select summary";
    let tokens = cut(&r, text);
    let next = page(&r, text, None, tokens).unwrap().next.unwrap();
    write(
        &mut r,
        "work",
        json!([{"op":"update","id":ids[0],"body":"Edited."}]),
    )
    .unwrap();
    page(&r, text, Some(&next), tokens).unwrap();
    write(&mut r,"work",json!([{"op":"create","type":"doc","fields":{"name":"unused","title":"Unused","doc_type":"page"}}])).unwrap();
    page(&r, text, Some(&next), tokens).unwrap();
    let doc = r
        .read()
        .query(&Scope::View("work".into()), "type = doc")
        .unwrap()
        .matches[0]
        .id
        .clone();
    write(
        &mut r,
        "work",
        json!([{"op":"create","type":"claim","parent":doc,"body":"New."}]),
    )
    .unwrap();
    assert_eq!(
        page(&r, text, Some(&next), tokens).unwrap_err().code,
        E_PAGE_STALE
    );
}
#[test]
fn qly3_projected_grouped_and_duplicate_rows_keep_cursor_identity() {
    let (_d, mut r, ids) = setup();
    let selected = "type = claim | select summary";
    let next = page(&r, selected, None, 55).unwrap().next.unwrap();
    write(
        &mut r,
        "work",
        json!([{"op":"update","id":ids[2],"body":"Changed."}]),
    )
    .unwrap();
    page(&r, selected, Some(&next), 55).unwrap(); // values are not identities
    let grouped = "type = claim | count by summary";
    let next = page(&r, grouped, None, 55).unwrap().next.unwrap();
    write(
        &mut r,
        "work",
        json!([{"op":"update","id":ids[2],"body":"Regrouped."}]),
    )
    .unwrap();
    assert_eq!(
        page(&r, grouped, Some(&next), 55).unwrap_err().code,
        E_PAGE_STALE
    );
}
#[test]
fn qly3_filter_and_query_cursors_are_stale_in_both_directions() {
    let (_d, r, _) = setup();
    let q = page(
        &r,
        "type = claim | select id",
        None,
        cut(&r, "type = claim | select id"),
    )
    .unwrap()
    .next
    .unwrap();
    assert_eq!(
        r.read()
            .query_page(
                &Scope::View("work".into()),
                "work",
                "type = claim",
                Some(&q),
                55
            )
            .unwrap_err()
            .code,
        E_PAGE_STALE
    );
    let f = r
        .read()
        .query_page(
            &Scope::View("work".into()),
            "work",
            "type = claim",
            None,
            55,
        )
        .unwrap()
        .next
        .unwrap();
    assert_eq!(
        page(&r, "type = claim | select id", Some(&f), 55)
            .unwrap_err()
            .code,
        E_PAGE_STALE
    );
}
#[test]
fn qly3_malformed_or_out_of_range_cursor_keeps_existing_refusal() {
    let (_d, r, _) = setup();
    let first = page(
        &r,
        "type = claim | select id",
        None,
        cut(&r, "type = claim | select id"),
    )
    .unwrap();
    for bad in [
        "wrong".to_string(),
        format!(
            "{}:{}",
            first.next.unwrap().split_once(':').unwrap().0,
            first.total
        ),
    ] {
        let e = page(&r, "type = claim | select id", Some(&bad), 55).unwrap_err();
        assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            (
                E_BAD_INPUT,
                "page is not a cursor from rdy_query's next",
                "pass next from the previous page, unchanged"
            )
        );
    }
}

#[test]
fn qly3_pages_match_exact_cursors_and_joined_rows_golden() {
    let (_dir, mut rdy, _) = setup();
    let text = "type = claim | select id";
    let budget = 55;
    let mut cursor = None;
    let mut pages = Vec::new();
    let mut joined = Vec::new();
    loop {
        let current = page(&rdy, text, cursor.as_deref(), budget).unwrap();
        joined.extend(current.rows.clone());
        cursor = current.next.clone();
        pages.push(current);
        if cursor.is_none() {
            break;
        }
    }
    let old_cursor = pages[0].next.clone().unwrap();
    let old_steps = pages[0].steps;
    write(&mut rdy, "work", json!([{"op":"create","type":"doc","fields":{"name":"unbound","title":"Unbound","doc_type":"page"}}])).unwrap();
    let after = page(&rdy, text, Some(&old_cursor), budget).unwrap();
    assert!(after.steps > old_steps);
    let actual = json!({"pages":pages,"joined":joined,"after_unbound":after});
    let golden =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/query-m5c/pages.json");
    let expected: Value = serde_json::from_slice(&std::fs::read(golden).unwrap()).unwrap();
    assert_eq!(actual, expected);
}
