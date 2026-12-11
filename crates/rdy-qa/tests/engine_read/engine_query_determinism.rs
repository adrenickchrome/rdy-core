//! Portable query bytes over the frozen dump and the manifest's fan-out recipes.
use rdy_engine::{Rdy, Scope};
use rdy_qa::fixtures::{as_agent, project, write, write_as};
use rdy_qa::mcp::McpClient;
use rdy_qa::packs::use_pack;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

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
    let input = manifest();
    capture_queries(r, &input["determinism_queries"], false)
}

fn capture_queries(r: &Rdy, queries: &Value, recipe: bool) -> Value {
    capture_queries_in_view(r, queries, recipe, "work")
}

fn capture_queries_in_view(r: &Rdy, queries: &Value, recipe: bool, view: &str) -> Value {
    let scope = Scope::View(view.into());
    let queries = queries.as_array().unwrap();
    let mut out = serde_json::Map::new();
    for text in queries {
        let text = text.as_str().unwrap();
        let state = r.read(); // fresh query context for every query
        let mut budgets: Box<dyn Iterator<Item = usize>> = if recipe {
            Box::new((100..=1000).step_by(10))
        } else {
            Box::new(21..=40)
        };
        let budget = budgets
            .find(|&n| {
                state
                    .query_rows_page(&scope, view, text, None, n)
                    .is_ok_and(|page| page.next.is_some())
            })
            .unwrap_or(if recipe { 1000 } else { 40 });
        let first = state
            .query_rows_page(&scope, view, text, None, budget)
            .unwrap();
        let mut pages = vec![first.clone()];
        let mut next = first.next;
        while let Some(cursor) = next {
            let page = r
                .read()
                .query_rows_page(&scope, view, text, Some(&cursor), budget)
                .unwrap();
            next = page.next.clone();
            pages.push(page);
        }
        out.insert(text.to_string(), json!(pages));
    }
    Value::Object(out)
}

fn recipe_ops_text(input: &Value, reverse_map: bool) -> String {
    let mut ops = input["recipe_ops"].as_array().unwrap().clone();
    let extra = &input["recipe_extra_ties"];
    assert_eq!(extra["id_format"], "c-{n:05}");
    for n in extra["first"].as_u64().unwrap()
        ..extra["first"].as_u64().unwrap() + extra["count"].as_u64().unwrap()
    {
        ops.push(json!({"op":"create","type":"claim","id":format!("c-{n:05}"),"parent":extra["parent"],"body":extra["body"]}));
    }
    let canonical = serde_json::to_string(&ops[2]["fields"]["obj"]).unwrap();
    let text = serde_json::to_string(&ops).unwrap();
    if !reverse_map {
        return text;
    }
    let authored = input["recipe_map_permutation"].as_str().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&canonical).unwrap(),
        serde_json::from_str::<Value>(authored).unwrap(),
        "both key orders must describe the same map"
    );
    assert_eq!(
        text.matches(&canonical).count(),
        1,
        "replace only the claim's map"
    );
    text.replacen(&canonical, authored, 1)
}

fn recipe_store(reverse_insertion: bool) -> (tempfile::TempDir, Rdy) {
    let input = manifest();
    let (dir, r) = project();
    drop(r);
    use_pack(
        dir.path(),
        "query-determinism",
        input["recipe_pack"].as_str().unwrap(),
        "",
    );
    let mut r = Rdy::open(dir.path()).unwrap();
    write(
        &mut r,
        "work",
        serde_json::from_str(&recipe_ops_text(&input, false)).unwrap(),
    )
    .unwrap();
    // Creation order is reading order. Permute later insertions into separate blocks instead.
    let mut updates = input["recipe_updates"].as_array().unwrap().clone();
    if reverse_insertion {
        updates.reverse();
    }
    write(&mut r, "work", Value::Array(updates)).unwrap();
    (dir, r)
}

fn raw_map_recipe_store(reverse_map: bool) -> (tempfile::TempDir, Rdy) {
    let input = manifest();
    let (dir, r) = project();
    drop(r);
    use_pack(
        dir.path(),
        "query-determinism",
        input["recipe_pack"].as_str().unwrap(),
        "",
    );
    // Both key orders cross the stdio JSON parser, rather than a Value-based helper.
    let ops_text = recipe_ops_text(&input, reverse_map);
    let mut mcp = McpClient::start(dir.path());
    mcp.call(
        "rdy_session",
        json!({"actor":"agent:qly8", "run":"map-order", "role":"writer", "view":"map-order"}),
    )
    .ok();
    let id = mcp.next_id();
    mcp.send_raw(&format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"rdy_write","arguments":{{"view":"map-order","ops":{ops_text}}}}}}}"#
    ));
    let reply = mcp.recv(id, Duration::from_secs(60));
    assert!(
        reply.get("error").is_none() && reply["result"]["isError"] != true,
        "{reply}"
    );
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("change"),
        "{reply}"
    );
    drop(mcp);
    let mut r = Rdy::open(dir.path()).unwrap();
    write_as(
        &mut r,
        &as_agent("agent:qly8", "map-order"),
        "map-order",
        input["recipe_updates"].clone(),
    )
    .unwrap();
    (dir, r)
}

#[test]
fn qly8_recipe_map_and_insertion_orders_keep_exact_bytes() {
    let input = manifest();
    let first = recipe_ops_text(&input, false);
    let permuted = recipe_ops_text(&input, true);
    assert_ne!(
        first, permuted,
        "submitted stdio ops must differ in key order"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&first).unwrap(),
        serde_json::from_str::<Value>(&permuted).unwrap(),
        "the two submitted ops must have identical logical content"
    );
    let golden: Value = serde_json::from_slice(
        &std::fs::read(root().join("tests/golden/query-m5c/determinism.json")).unwrap(),
    )
    .unwrap();
    let (_base_dir, base) = recipe_store(false);
    let expected =
        serde_json::to_vec(&capture_queries(&base, &input["recipe_queries"], true)).unwrap();
    let (_dir, inserted) = recipe_store(true);
    assert_eq!(
        serde_json::to_vec(&capture_queries(&inserted, &input["recipe_queries"], true)).unwrap(),
        expected
    );
    let (_first_dir, first_store) = raw_map_recipe_store(false);
    let (_permuted_dir, permuted_store) = raw_map_recipe_store(true);
    assert_eq!(
        serde_json::to_vec(&capture_queries_in_view(
            &first_store,
            &input["recipe_queries"],
            true,
            "map-order"
        ))
        .unwrap(),
        serde_json::to_vec(&capture_queries_in_view(
            &permuted_store,
            &input["recipe_queries"],
            true,
            "map-order"
        ))
        .unwrap(),
    );
    assert_eq!(
        capture_queries(&base, &input["recipe_queries"], true),
        golden["recipe"]
    );
}

#[test]
fn qly8_child_recipe_capture() {
    if std::env::var_os("RDY_QUERY_CAPTURE_CHILD").is_none() {
        return;
    }
    let (_dir, r) = recipe_store(false);
    println!(
        "RDY_QUERY_CAPTURE:{}",
        capture_queries(&r, &manifest()["recipe_queries"], true)
    );
}

#[test]
fn qly8_fresh_process_preserves_recipe_bytes() {
    let (_dir, r) = recipe_store(false);
    let expected = capture_queries(&r, &manifest()["recipe_queries"], true);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "engine_query_determinism::qly8_child_recipe_capture",
            "--exact",
            "--nocapture",
        ])
        .env_remove("RUST_TEST_THREADS")
        .env("RDY_QUERY_CAPTURE_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let captured = stdout
        .lines()
        .find_map(|line| {
            line.split_once("RDY_QUERY_CAPTURE:")
                .map(|(_, bytes)| bytes)
        })
        .expect("child capture marker");
    assert_eq!(serde_json::from_str::<Value>(captured).unwrap(), expected);
    // The child above isolates a read context; this second child is the actual rdy
    // stdio executable, not a re-exec of this test binary.
    drop(r);
    let mut mcp = McpClient::start(_dir.path());
    mcp.call(
        "rdy_session",
        json!({"actor":"agent:qly8", "run":"fresh", "role":"reader", "view":"work"}),
    )
    .ok();
    let text = "type = claim | select id summary lifecycle fields.list fields.obj fields.missing | sort summary";
    let page = mcp
        .call("rdy_query", json!({"query":text,"max_tokens":100}))
        .ok();
    assert_eq!(page, expected[text][0]);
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
    assert_eq!(fanout_input_digest(&a), golden["caps"]["input_digest_500"]);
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
    assert_eq!(fanout_input_digest(&c), golden["caps"]["input_digest_501"]);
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
    for query in m["recipe_queries"].as_array().unwrap() {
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
    let (_dir, recipe) = recipe_store(false);
    let pages = capture_queries(&recipe, &m["recipe_queries"], true);
    assert_eq!(pages, golden["recipe"]);
    assert!(pages.to_string().contains("\"next\""), "recipe must page");
    let projection = &pages["type = claim | select id summary lifecycle fields.list fields.obj fields.missing | sort summary"];
    assert_eq!(projection[0]["total"], 25);
    assert_eq!(
        projection[0]["rows"][1][3],
        json!(["nested", {"a":true,"b":[2,1]}])
    );
    assert_eq!(
        projection[0]["rows"][1][4],
        json!({"a":{"nested":"yes"},"z":[false,null]})
    );
    assert!(projection[0]["rows"][1][5].is_null());
    assert_eq!(projection[0]["rows"][1][2], "draft");
    let paths = &pages["id = c-00001 | follow out describes 1..2 | select id depth via lifecycle | sort depth"];
    assert_eq!(
        paths[0]["rows"][2],
        json!(["c-00004", 2, ["c-00002"], "draft"])
    );
    assert!(
        pages.to_string().contains("nested"),
        "recipe must preserve JSON"
    );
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
