//! Portable query bytes over the frozen dump and the manifest's fan-out recipes.
use rdy_engine::{Rdy, Scope};
use rdy_qa::fixtures::{project, write};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

fn root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn manifest() -> Value {
    serde_json::from_slice(&std::fs::read(root().join("fixtures/query/m5c-input-v1.json")).unwrap())
        .unwrap()
}

fn loaded() -> (tempfile::TempDir, Rdy) {
    let source = root().join("fixtures/query/m5c-store-v1.rdydump");
    assert_eq!(
        format!("{:x}", Sha256::digest(std::fs::read(&source).unwrap())),
        manifest()["dump_sha256"]
    );
    let dir = tempfile::tempdir().unwrap();
    rdy_engine::load::load(&source, dir.path()).unwrap();
    let r = Rdy::open(dir.path()).unwrap();
    assert_eq!(
        rdy_model::Hash::of(
            &serde_json::to_vec(
                &r.read()
                    .query_rows(
                        &Scope::View("work".into()),
                        "type = claim | select id type summary"
                    )
                    .unwrap()
                    .rows
            )
            .unwrap()
        )
        .to_string(),
        manifest()["logical_content_blake3"]
    );
    (dir, r)
}

fn capture(r: &Rdy) -> Value {
    let scope = Scope::View("work".into());
    let input = manifest();
    let queries = input["determinism_queries"].as_array().unwrap();
    let mut out = serde_json::Map::new();
    for text in queries {
        let text = text.as_str().unwrap();
        let state = r.read(); // fresh query context for every query
        let budget = (21..=40)
            .find(|&n| {
                state
                    .query_rows_page(&scope, "work", text, None, n)
                    .is_ok_and(|page| page.next.is_some())
            })
            .unwrap_or(40);
        let first = state
            .query_rows_page(&scope, "work", text, None, budget)
            .unwrap();
        let mut pages = vec![first.clone()];
        let mut next = first.next;
        while let Some(cursor) = next {
            let page = r
                .read()
                .query_rows_page(&scope, "work", text, Some(&cursor), budget)
                .unwrap();
            next = page.next.clone();
            pages.push(page);
        }
        out.insert(text.to_string(), json!(pages));
    }
    Value::Object(out)
}

#[test]
fn qly8_same_store_repeats_identical_rows_steps_cursors_and_bytes() {
    let (_dir, r) = loaded();
    let first = serde_json::to_vec(&capture(&r)).unwrap();
    for _ in 0..3 {
        assert_eq!(serde_json::to_vec(&capture(&r)).unwrap(), first);
    }
    let golden: Value = serde_json::from_slice(
        &std::fs::read(root().join("tests/golden/query-m5c/determinism.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(capture(&r), golden["dump"]);
    // The two-row reference dump fits on one page. A fixed larger input exercises the actual
    // cursor bytes, including identities hidden by projection, across fresh read contexts.
    let (_scratch, mut larger) = project();
    let mut ops = vec![
        json!({"op":"create","type":"doc","id":"$d","fields":{"name":"pages","title":"Pages","doc_type":"page"}}),
    ];
    ops.extend((0..33).map(|n| json!({"op":"create","type":"claim","id":format!("c-{n:05}"),"parent":"$d","body":"Tie."})));
    write(&mut larger, "work", Value::Array(ops)).unwrap();
    let scope = Scope::View("work".into());
    let query = "type = claim | select summary | sort summary";
    let budget = (1..1000)
        .find(|&n| {
            larger
                .read()
                .query_rows_page(&scope, "work", query, None, n)
                .is_ok_and(|page| page.next.is_some())
        })
        .unwrap();
    let first_page = larger
        .read()
        .query_rows_page(&scope, "work", query, None, budget)
        .unwrap();
    let cursor = first_page.next.as_ref().unwrap();
    for _ in 0..3 {
        assert_eq!(
            larger
                .read()
                .query_rows_page(&scope, "work", query, None, budget)
                .unwrap(),
            first_page
        );
        let second = larger
            .read()
            .query_rows_page(&scope, "work", query, Some(cursor), budget)
            .unwrap();
        assert_eq!(second.steps, first_page.steps);
        assert!(!second.rows.is_empty());
    }
}

#[test]
fn qly8_reopen_and_reindex_preserve_query_bytes() {
    let (dir, mut r) = loaded();
    let before = serde_json::to_vec(&capture(&r)).unwrap();
    drop(r);
    r = Rdy::open(dir.path()).unwrap();
    assert_eq!(serde_json::to_vec(&capture(&r)).unwrap(), before);
    r.reindex().unwrap();
    assert_eq!(serde_json::to_vec(&capture(&r)).unwrap(), before);
    drop(r);
    let r = Rdy::open(dir.path()).unwrap();
    assert_eq!(serde_json::to_vec(&capture(&r)).unwrap(), before);
}

fn fanout_id(prefix: &str, n: usize) -> String {
    let digits: String = (0..5)
        .rev()
        .map(|shift| rdy_model::CROCKFORD[(n >> (shift * 5)) & 31] as char)
        .collect();
    format!("{prefix}-{digits}")
}

fn fanout(targets: usize, reverse: bool) -> (tempfile::TempDir, Rdy, String) {
    let recipe = &manifest()["fanout_cost_recipe"];
    assert_eq!(recipe["starts"], 500);
    let (dir, mut r) = project();
    let hub = fanout_id("p", 500);
    let mut edges: Vec<_> = (0..targets).map(|n| fanout_id("p", 501 + n)).collect();
    if reverse {
        edges.reverse();
    }
    let mut ops = vec![
        json!({"op":"create","type":"doc","id":"$d","fields":{"name":"fanout","title":"Fanout","doc_type":"page"}}),
        json!({"op":"create","type":"section","id":"$s","parent":"$d","fields":{"title":"Fanout"}}),
    ];
    ops.extend((0..targets).map(|n| json!({"op":"create","type":"prose","id":fanout_id("p", 501+n),"parent":"$s","body":"Target."})));
    ops.push(json!({"op":"create","type":"prose","id":hub,"parent":"$s","body":"Hub.","links":{"describes":edges}}));
    ops.extend((0..500).map(|n| json!({"op":"create","type":"claim","id":fanout_id("c",n),"parent":"$s","body":"Start.","links":{"describes":[hub]}})));
    write(&mut r, "work", Value::Array(ops)).unwrap();
    let text = "type = claim | follow out describes | follow out describes".to_string();
    (dir, r, text)
}

fn refusal(r: &Rdy, text: &str) -> Value {
    let err = r
        .read()
        .query_rows(&Scope::View("work".into()), text)
        .unwrap_err();
    json!({"code":err.code,"message":err.message,"fix":err.fix})
}

fn fanout_input_digest(r: &Rdy) -> String {
    let materialized = r.read().materialized(&Scope::View("work".into())).unwrap();
    let mut blocks: Vec<_> = materialized
        .iter()
        .filter(|b| b.block_type == "claim" || b.block_type == "prose")
        .map(|b| {
            let mut ends: Vec<_> = b
                .links
                .values()
                .flatten()
                .map(|link| link.target.to_string())
                .collect();
            ends.sort();
            json!([b.id.to_string(), b.block_type, b.body, ends])
        })
        .collect();
    blocks.sort_by(|a, b| a[0].as_str().cmp(&b[0].as_str()));
    rdy_model::Hash::of(&serde_json::to_vec(&blocks).unwrap()).to_string()
}

#[test]
fn qly8_edge_storage_order_cannot_change_rows_steps_or_refusals() {
    let golden: Value = serde_json::from_slice(
        &std::fs::read(root().join("tests/golden/query-m5c/determinism.json")).unwrap(),
    )
    .unwrap();
    let (_a, a, text) = fanout(500, false);
    let (_b, b, _) = fanout(500, true);
    assert_eq!(fanout_input_digest(&a), fanout_input_digest(&b));
    let normal = a
        .read()
        .query_rows(
            &Scope::View("work".into()),
            &format!("{text} | limit 3 | select id depth via"),
        )
        .unwrap();
    let reversed = b
        .read()
        .query_rows(
            &Scope::View("work".into()),
            &format!("{text} | limit 3 | select id depth via"),
        )
        .unwrap();
    assert_eq!(
        serde_json::to_vec(&normal).unwrap(),
        serde_json::to_vec(&reversed).unwrap()
    );
    let next = format!("{text}{} | limit 247998 | sort id", " | sort id".repeat(12));
    assert_eq!(refusal(&a, &next), refusal(&b, &next));
    assert_eq!(refusal(&a, &next), golden["caps"]["step_refusal"]);
    let exact = format!("{text}{} | limit 247997 | sort id", " | sort id".repeat(12));
    let rows = a
        .read()
        .query_rows(&Scope::View("work".into()), &exact)
        .unwrap();
    assert_eq!(
        json!({"steps":rows.steps,"rows":rows.rows.len(),"stage":17}),
        golden["caps"]["step_success"]
    );
    let (_c, c, _) = fanout(501, false);
    let rows = a
        .read()
        .query_rows(&Scope::View("work".into()), &text)
        .unwrap();
    assert_eq!(
        json!({"steps":rows.steps,"rows":rows.rows.len()}),
        golden["caps"]["row_success"]
    );
    assert_eq!(refusal(&c, &text), golden["caps"]["row_refusal"]);
}

#[test]
fn qly8_three_target_golden_has_no_tension_or_host_input() {
    let m = manifest();
    assert_eq!(
        m["native_targets"],
        json!([
            "aarch64-apple-darwin",
            "x86_64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc"
        ])
    );
    for query in m["determinism_queries"].as_array().unwrap() {
        assert!(!query.as_str().unwrap().contains("tension"));
    }
    let golden: Value = serde_json::from_slice(
        &std::fs::read(root().join("tests/golden/query-m5c/determinism.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(golden["dump_sha256"], m["dump_sha256"]);
    assert_eq!(
        golden["logical_content_blake3"],
        m["logical_content_blake3"]
    );
    assert_eq!(golden["native_targets"], m["native_targets"]);
    let (_dir, r) = loaded();
    assert_eq!(capture(&r), golden["dump"]);
}

#[test]
fn qly8_read_only_queries_leave_log_and_meta_sentinels_unchanged() {
    let (dir, r) = loaded();
    let store = dir.path().join(".rdy/store");
    let mut paths = vec![store.join("FORMAT"), store.join("FEATURES")];
    let segments = store.join("segments");
    paths.extend(
        std::fs::read_dir(segments)
            .unwrap()
            .map(|entry| entry.unwrap().path()),
    );
    paths.sort();
    assert!(paths.len() > 2, "the log has at least one segment");
    let before: Vec<_> = paths
        .iter()
        .map(|path| std::fs::read(path).unwrap())
        .collect();
    let _ = capture(&r);
    for (path, bytes) in paths.iter().zip(before) {
        assert_eq!(std::fs::read(path).unwrap(), bytes, "{}", path.display());
    }
    assert_eq!(
        paths.len() - 2,
        std::fs::read_dir(store.join("segments")).unwrap().count()
    );
}
