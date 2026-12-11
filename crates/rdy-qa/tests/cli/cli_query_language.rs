//! Query CLI routing and byte-preserving filter compatibility.
use rdy_daemon::Proto;
use rdy_engine::Rdy;
use rdy_qa::daemon::{Hosted, Served};
use rdy_qa::fixtures::{land, write};
use rdy_qa::mcp::McpClient;
use rdy_qa::skip::{self, Why};
use serde_json::{Value, json};
use std::process::Output;

fn project() -> (Served, String) {
    let s = Served::new();
    let mut r = Rdy::open(s.dir.path()).unwrap();
    let created = write(&mut r, "seed", json!([
        {"op":"create","type":"doc","id":"$d","fields":{"name":"guide","title":"Guide","doc_type":"page"}},
        {"op":"create","type":"section","id":"$s","parent":"$d","fields":{"title":"Résumé"}},
        {"op":"create","type":"claim","id":"$c","parent":"$s","body":"Hello."}
    ])).unwrap();
    land(&mut r, "seed").unwrap();
    r.close().unwrap();
    (s, created.created["$c"].clone())
}

#[test]
fn qly6_help_prints_filter_then_query_guide() {
    let (s, _) = project();
    let out = s.rdy(&["q", "--help"]);
    assert!(out.status.success());
    let help = String::from_utf8(out.stdout).unwrap();
    let filter = help.find(rdy_schema::filter::FILTER_GUIDE).unwrap();
    let query = help.find(rdy_schema::query::QUERY_GUIDE).unwrap();
    assert!(filter < query);
    s.stop();
}

fn assert_predecessor_golden(s: &Served, claim: &str, name: &str, args: &[&str]) {
    // Captured from the 0.70.0 binary on this fixture; only generated IDs vary.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let goldens: Value = serde_json::from_slice(
        &std::fs::read(root.join("tests/golden/query-m5c/cli-no-stage-predecessor.json")).unwrap(),
    )
    .unwrap();
    let section = s.json(&["--json", "q", "type = section"]).1["matches"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let expected = &goldens[name];
    assert!(expected.is_object(), "missing predecessor golden {name}");
    let expand = |key: &str| {
        expected[key]
            .as_str()
            .unwrap()
            .replace("<CLAIM_ID>", claim)
            .replace("<SECTION_ID>", &section)
            .into_bytes()
    };
    let out = s.rdy(args);
    assert_eq!(
        out.status.code(),
        expected["code"].as_i64().map(|n| n as i32),
        "{name}"
    );
    assert_eq!(out.stdout, expand("stdout"), "{name} stdout");
    assert_eq!(out.stderr, expand("stderr"), "{name} stderr");
}

fn legacy(s: &Served, args: &[&str]) -> Option<Output> {
    let binary = std::env::var_os("RDY_PREDECESSOR_BIN")?;
    Some(
        std::process::Command::new(binary)
            .args(["--project"])
            .arg(s.dir.path())
            .args(args)
            .envs(s.env_pairs())
            .env_remove("RDY_ACTOR")
            .env_remove("RDY_RUN")
            .output()
            .unwrap(),
    )
}

fn same(a: &Output, b: &Output) {
    assert_eq!(
        a.status.code(),
        b.status.code(),
        "legacy stderr: {}",
        String::from_utf8_lossy(&b.stderr)
    );
    assert_eq!(a.stdout, b.stdout);
    assert_eq!(a.stderr, b.stderr);
}

fn compare_legacy(s: &Served, args: &[&str]) {
    if let Some(old) = legacy(s, args) {
        same(&s.rdy(args), &old);
    }
}

#[test]
fn qly5_no_stage_stdout_stderr_and_status_are_byte_identical() {
    let (s, claim) = project();
    for (name, args) in [
        ("one-text", vec!["q", "type = claim"]),
        ("one-json", vec!["--json", "q", "type = claim"]),
        ("many-text", vec!["q", "type = claim or type = section"]),
        (
            "many-json",
            vec!["--json", "q", "type = claim or type = section"],
        ),
        ("invalid-text", vec!["q", "tpye = claim"]),
        ("invalid-json", vec!["--json", "q", "tpye = claim"]),
    ] {
        assert_predecessor_golden(&s, &claim, name, &args);
    }
    s.stop();
}

#[test]
fn qly5_pipe_values_and_custom_pack_links_route_correctly() {
    let (s, claim) = project();
    for query in [
        "key = |",
        "type = claim | select id",
        "type = claim | limit 1",
    ] {
        let out = s.rdy(&["--json", "q", query]);
        if query == "key = |" {
            assert_predecessor_golden(&s, &claim, "pipe-json", &["--json", "q", query]);
            assert_predecessor_golden(&s, &claim, "pipe-text", &["q", query]);
        } else {
            assert!(
                out.status.success(),
                "{query}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(v["rows"].is_array(), "{v}");
        }
    }
    s.stop();

    let custom = Served::new();
    rdy_qa::packs::use_pack(
        custom.dir.path(),
        "query-cli",
        "name: query-cli\nversion: \"1\"\nextends: rdy-standard\nlink_types: [my_custom]\nblock_types:\n  claim:\n    prefix: c\n    traits: [normative, describes]\n    body: required\n    fields:\n      label: { kind: str }\n",
        "",
    );
    let mut r = Rdy::open(custom.dir.path()).unwrap();
    write(&mut r, "work", json!([
        {"op":"create","type":"doc","id":"$d","fields":{"name":"guide","title":"Guide","doc_type":"page"}},
        {"op":"create","type":"section","id":"$s","parent":"$d","fields":{"title":"Résumé"}},
        {"op":"create","type":"claim","id":"$target","parent":"$s","body":"Target.","fields":{"label":"é"}},
        {"op":"create","type":"claim","id":"$source","parent":"$s","body":"Source.","fields":{"label":"source"},"links":{"my_custom":["$target"]}}
    ])).unwrap();
    r.close().unwrap();
    let query = "type = claim and fields.label = source | follow out my_custom as Dest | select start.fields.label Dest.fields.label";
    let (ok, rows) = custom.json(&["--json", "q", query, "--scope", "work"]);
    assert!(ok, "{rows}");
    assert_eq!(rows["rows"], json!([["source", "é"]]));
    assert_eq!(
        rows["columns"],
        json!(["start.fields.label", "dest.fields.label"])
    );
    custom.stop();
    let mut mcp = McpClient::start(custom.dir.path());
    mcp.call(
        "rdy_session",
        json!({"actor":"agent:qly5", "run":"custom", "role":"reader", "view":"work"}),
    )
    .ok();
    let via_mcp = mcp.call("rdy_query", json!({"query":query})).ok();
    assert_eq!(rows["columns"], via_mcp["columns"]);
    assert_eq!(rows["rows"], via_mcp["rows"]);
}

#[test]
fn qly5_staged_text_headers_columns_and_values_are_exact() {
    let (s, id) = project();
    let query = "type = claim | select id path fields.missing type";
    let out = s.rdy(&["q", query]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.stdout,
        format!("1 row\nid  path  fields.missing  type\n{id}  guide  -  claim\n").into_bytes()
    );
    let empty = s.rdy(&["q", "type = decision | select id"]);
    assert_eq!(empty.stdout, b"0 rows\nid\n");
    s.stop();
}

#[test]
fn qly5_json_and_daemon_rows_match_without_paging() {
    let (s, _) = project();
    let query = "type = claim | select id type";
    let (ok, v) = s.json(&["--json", "q", query]);
    assert!(ok, "{v}");
    assert_eq!(v["columns"], json!(["id", "type"]));
    assert_eq!(v["total"], 1);
    assert_eq!(v["rows"].as_array().unwrap().len(), 1);
    assert!(v["steps"].is_number());
    assert!(v.get("next").is_none());
    s.stop();
    // Rehost the exact store in-process, so the ctl client and daemon share a build.
    let mut s = s;
    let dir = std::mem::replace(&mut s.dir, rdy_qa::daemon::short_tempdir());
    let host = Hosted::start_in(dir);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let daemon = rt.block_on(async {
        let mut c = host.connect(Proto::Ctl).await;
        c.ctl("session", json!({"actor":"human:qa", "run":"qly5"}))
            .await
            .unwrap();
        c.ctl("query", json!({"query":query, "scope":"canon"}))
            .await
            .unwrap()
    });
    assert_eq!(v["columns"], daemon["columns"]);
    assert_eq!(v["rows"], daemon["rows"]);
    assert_eq!(
        v, daemon,
        "CLI must expose the complete unpaged daemon result"
    );
    drop(host);
}

#[test]
fn qly5_cli_scope_defaults_and_explicit_scopes_match_the_contract() {
    let (s, _) = project();
    let q = "type = claim | select id";
    same(
        &s.rdy(&["--json", "q", q]),
        &s.rdy(&["--json", "q", q, "--scope", "canon"]),
    );
    let missing = s.rdy(&["q", q, "--scope", "view:missing"]);
    assert!(!missing.status.success());
    s.stop();
}

#[test]
fn qly5_existing_flags_and_positional_identity_stay_equal() {
    let (s, claim) = project();
    for (name, args) in [
        ("one-text", vec!["q", "type = claim", "--scope", "canon"]),
        (
            "one-json",
            vec!["--json", "q", "type = claim", "--scope", "canon"],
        ),
    ] {
        assert_predecessor_golden(&s, &claim, name, &args);
    }
    s.stop();
}

#[test]
fn qly5_live_predecessor_comparison_when_available() {
    if std::env::var_os("RDY_PREDECESSOR_BIN").is_none() {
        skip::skip(
            "qly5_live_predecessor_comparison_when_available",
            Why::Prerequisite,
            "RDY_PREDECESSOR_BIN is not set",
        );
        return;
    }
    let (s, _) = project();
    for args in [
        vec!["q", "type = claim"],
        vec!["--json", "q", "type = claim"],
        vec!["q", "type = claim or type = section"],
        vec!["--json", "q", "type = claim or type = section"],
        vec!["q", "type = decision"],
        vec!["--json", "q", "type = decision"],
        vec!["q", "tpye = claim"],
        vec!["--json", "q", "tpye = claim"],
        vec!["q", "key = |"],
        vec!["--json", "q", "key = |"],
        vec!["q", "type = claim", "--scope", "canon"],
        vec!["--json", "q", "type = claim", "--scope", "canon"],
    ] {
        compare_legacy(&s, &args);
    }
    s.stop();
}

#[test]
fn qly5_four_query_goldens_hold_exact_bytes() {
    let (s, _) = project();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/query-m5c");
    for (name, args) in [
        ("cli-no-stage.txt", vec!["q", "type = decision"]),
        ("cli-no-stage.json", vec!["--json", "q", "type = decision"]),
        ("cli-stages.txt", vec!["q", "type = decision | select id"]),
        (
            "cli-stages.json",
            vec!["--json", "q", "type = decision | select id"],
        ),
    ] {
        let out = s.rdy(&args);
        assert!(
            out.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        assert_eq!(
            out.stdout,
            std::fs::read(root.join(name)).unwrap(),
            "{name}: {:?}",
            out.stdout
        );
        assert!(out.stderr.is_empty());
    }
    s.stop();
}

// The store-backed 1,001-block fan-out reaches the language's exact row cap.
fn fanout_id(prefix: char, n: usize) -> String {
    let digits: String = (0..5)
        .rev()
        .map(|shift| rdy_model::CROCKFORD[(n >> (shift * 5)) & 31] as char)
        .collect();
    format!("{prefix}-{digits}")
}

#[test]
fn qly5_full_250000_rows_are_printed_without_a_cursor() {
    let s = Served::new();
    let mut r = Rdy::open(s.dir.path()).unwrap();
    let mut ops = vec![
        json!({"op":"create","type":"doc","id":"$d","fields":{"name":"fanout","title":"Fanout","doc_type":"page"}}),
        json!({"op":"create","type":"section","id":"$s","parent":"$d","fields":{"title":"Fanout"}}),
    ];
    for n in 0..500 {
        ops.push(json!({"op":"create","type":"prose","id":fanout_id('p', 501+n),"parent":"$s","body":"Target."}));
    }
    let hub = fanout_id('p', 500);
    ops.push(
        json!({"op":"create","type":"prose","id":hub,"parent":"$s","body":"Hub.",
        "links":{"describes":(0..500).map(|n| fanout_id('p', 501+n)).collect::<Vec<_>>()}}),
    );
    for n in 0..500 {
        ops.push(
            json!({"op":"create","type":"claim","id":fanout_id('c', n),"parent":"$s",
            "body":"Start.","links":{"describes":[hub]}}),
        );
    }
    write(&mut r, "work", Value::Array(ops)).unwrap();
    r.close().unwrap();
    let query = "type = claim | follow out describes | follow out describes";
    let out = s.rdy(&["q", query, "--scope", "work"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.starts_with(b"250000 rows\n"));
    assert_eq!(out.stdout.iter().filter(|&&b| b == b'\n').count(), 250_002);
    let j = s.rdy(&["--json", "q", query, "--scope", "work"]);
    assert!(j.status.success(), "{}", String::from_utf8_lossy(&j.stderr));
    let value: Value = serde_json::from_slice(&j.stdout).unwrap();
    assert_eq!(value["total"], 250_000);
    assert_eq!(value["rows"].as_array().unwrap().len(), 250_000);
    assert!(value.get("next").is_none());
    s.stop();
}

#[test]
fn qly7_cli_query_refusals_keep_the_legacy_filter_branch() {
    let (s, claim) = project();
    let golden: Value =
        serde_json::from_str(include_str!("../golden/query-m5c/refusals.json")).unwrap();
    for case in golden["syntax"].as_array().unwrap() {
        let text = case["query"].as_str().unwrap();
        let message = case["message"].as_str().unwrap();
        let fix = case["fix"].as_str().unwrap();
        let code = case["code"].as_str().unwrap();
        let plain = s.rdy(&["q", text]);
        assert_eq!(plain.status.code(), Some(1), "{text}");
        assert!(plain.stdout.is_empty(), "{text}");
        assert_eq!(
            plain.stderr,
            format!("error {code}: {message}\nfix: {fix}\n").into_bytes(),
            "{text}"
        );
        let json = s.rdy(&["--json", "q", text]);
        assert_eq!(json.status.code(), Some(1), "{text}");
        assert!(json.stdout.is_empty(), "{text}");
        assert_eq!(
            json.stderr,
            format!(
                "{{\"code\":{},\"message\":{},\"fix\":{}}}\n",
                json!(code),
                json!(message),
                json!(fix)
            )
            .into_bytes(),
            "{text}"
        );
    }
    assert_predecessor_golden(&s, &claim, "invalid-text", &["q", "tpye = claim"]);
    assert_predecessor_golden(&s, &claim, "invalid-json", &["--json", "q", "tpye = claim"]);
    assert_predecessor_golden(&s, &claim, "pipe-text", &["q", "key = |"]);
    assert_predecessor_golden(&s, &claim, "pipe-json", &["--json", "q", "key = |"]);
    s.stop();
}
