//! qly4: the legacy block and new row modes of rdy_query.
use crate::mcp_diff::st_with_work;
use rdy_engine::Rdy;
use rdy_engine::Scope;
use rdy_engine::engine::Local;
use rdy_mcp::http::HttpMcp;
use rdy_mcp::notify::NotifyHub;
use rdy_mcp::tools::{McpState, rdy_query};
use rdy_qa::fixtures::project;
use rdy_qa::mcp::{McpClient, Reply};
use serde_json::{Value, json};
use std::sync::Arc;

fn query(st: &mut McpState, args: Value) -> Result<Value, rdy_engine::RdyError> {
    rdy_query(st, serde_json::from_value(args).unwrap())
}

#[test]
fn qly6_schema_adds_query_and_preserves_filter_and_module_guides() {
    let (_dir, mut st, _) = st_with_work(1);
    let schema =
        rdy_mcp::tools::rdy_schema(&mut st, serde_json::from_value(json!({})).unwrap()).unwrap();
    assert_eq!(schema["query"], rdy_schema::query::QUERY_GUIDE);
    assert_eq!(schema["filter"], rdy_schema::filter::FILTER_GUIDE);
    assert_eq!(schema["checks"]["rules"]["grammar"], "filter");
    assert!(schema["checks"]["rules"]["module"].is_object());
}

#[test]
fn qly4_mcp_filter_bytes_and_query_rows_use_separate_modes() {
    let (_dir, mut st, _) = st_with_work(5);
    let old = query(&mut st, json!({"filter":"type = claim"})).unwrap();
    let read = st.engine.read();
    assert_eq!(
        old,
        serde_json::to_value(
            read.query_page(
                &Scope::View("work".into()),
                "work",
                "type = claim",
                None,
                4000
            )
            .unwrap()
        )
        .unwrap()
    );
    drop(read);
    let rows = query(&mut st, json!({"query":"type = claim"})).unwrap();
    assert_eq!(rows["columns"], json!(["id", "type", "path", "summary"]));
    assert_eq!(rows["rows"].as_array().unwrap().len(), 15);
    assert_eq!(rows["total"], 15);
    assert!(rows["steps"].as_u64().unwrap() > 0);
    assert!(old.get("rows").is_none() && rows.get("matches").is_none());
}

#[test]
fn qly4_exactly_one_source_and_unknown_keys_are_refused() {
    let (_dir, mut st, _) = st_with_work(1);
    for (args, message) in [
        (json!({}), "rdy_query needs filter or query"),
        (
            json!({"filter":"type = claim", "query":"type = claim"}),
            "give filter or query, not both",
        ),
    ] {
        let err = query(&mut st, args).unwrap_err();
        assert_eq!(
            (err.code, err.message.as_str(), err.fix.as_str()),
            (
                "E_BAD_INPUT",
                message,
                "pass filter to select blocks, or query to get rows"
            )
        );
    }
    let (dir, r) = project();
    drop(r);
    let mut c = McpClient::start(dir.path());
    c.call(
        "rdy_session",
        json!({"actor":"agent:qly4", "run":"unknown", "role":"reader"}),
    )
    .ok();
    let Reply::ToolError(err) =
        c.call("rdy_query", json!({"query":"type = claim", "qurey":"oops"}))
    else {
        panic!("unknown field accepted")
    };
    assert_eq!(err["code"], "E_BAD_INPUT");
    assert!(err["fix"].as_str().unwrap().contains("query"), "{err}");
}

#[test]
fn qly4_token_bound_at_and_past_100000() {
    let (_dir, mut st, _) = st_with_work(1);
    assert!(
        query(
            &mut st,
            json!({"query":"type = claim", "max_tokens":100000})
        )
        .is_ok()
    );
    let e = query(
        &mut st,
        json!({"query":"type = claim", "max_tokens":100001}),
    )
    .unwrap_err();
    assert_eq!(e.code, "E_LIMIT");
    assert_eq!(e.message, "max_tokens 100001 is over the limit of 100000");
}

#[test]
fn qly4_stdio_http_and_engine_rows_agree() {
    let (dir, mut st, _) = st_with_work(2);
    let expected = st
        .engine
        .read()
        .query_rows_page(
            &Scope::View("work".into()),
            "work",
            "type = claim | select id type",
            None,
            4000,
        )
        .unwrap();
    let got = query(&mut st, json!({"query":"type = claim | select id type"})).unwrap();
    assert_eq!(got, serde_json::to_value(expected).unwrap());
    let engine = std::sync::Arc::downgrade(&st.engine);
    let http = HttpMcp::new(st.engine.clone(), NotifyHub::new());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let post = |id: u64, tool: &str, args: Value| {
        let body = json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{
            "name":tool, "arguments":args,
            "_meta":{"rdy/actor":"agent:qly4h", "rdy/run":"http"}
        }});
        runtime.block_on(async {
            let p = http
                .post(
                    &[
                        ("host", "localhost"),
                        ("accept", "application/json, text/event-stream"),
                        ("content-type", "application/json"),
                        ("mcp-protocol-version", "2025-11-25"),
                    ],
                    body.to_string().into_bytes(),
                )
                .await;
            assert_eq!(p.status, 200, "{p:?}");
            p.reply()
        })
    };
    let opened = post(
        1,
        "rdy_session",
        json!({"actor":"agent:qly4h", "run":"http", "role":"reader", "view":"work"}),
    );
    assert_ne!(opened["result"]["isError"], true, "{opened}");
    let via_http = post(
        2,
        "rdy_query",
        json!({"query":"type = claim | select id type"}),
    );
    assert_ne!(via_http["result"]["isError"], true, "{via_http}");
    let mut body: Value =
        serde_json::from_str(via_http["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(body.as_object_mut().unwrap().remove("reminder").is_some());
    assert_eq!(body, got);
    drop(http);
    // A request's task can outlive its reply and holds the engine until the
    // runtime ends it, so the runtime goes before the stdio server opens the store.
    drop(runtime);
    // The process-backed stdio tool uses the same persisted state and session view.
    drop(st);
    assert!(
        engine.upgrade().is_none(),
        "the in-process engine still holds the store, so the stdio server would see E_LOCKED"
    );
    let mut c = McpClient::start(dir.path());
    c.call(
        "rdy_session",
        json!({"actor":"agent:qly4", "run":"rows", "role":"reader", "view":"work"}),
    )
    .ok();
    assert_eq!(
        c.call(
            "rdy_query",
            json!({"query":"type = claim | select id type"})
        )
        .ok(),
        got
    );
}

#[test]
fn qly4_query_pages_use_session_scope_and_whole_query_steps() {
    let (_dir, mut st, _) = st_with_work(60);
    let text = "type = claim | select id type";
    let mut reply = query(&mut st, json!({"query":text,"max_tokens":200})).unwrap();
    let total = reply["total"].as_u64().unwrap();
    let steps = reply["steps"].clone();
    let mut rows = vec![];
    loop {
        rows.extend(reply["rows"].as_array().unwrap().clone());
        let Some(next) = reply["next"].as_str() else {
            break;
        };
        reply = query(&mut st, json!({"query":text,"max_tokens":200,"page":next})).unwrap();
        assert_eq!(reply["steps"], steps);
        assert!(rows.len() < 100);
    }
    assert_eq!(rows.len() as u64, total);
    assert_eq!(total, 70);
    assert_eq!(
        query(&mut st, json!({"query":text,"scope":"canon"})).unwrap()["total"],
        10
    );
}

#[test]
fn qly4_query_preserves_ranked_search_and_module_schema_surfaces() {
    let (_dir, mut st, _) = st_with_work(1);
    let before =
        rdy_mcp::tools::rdy_schema(&mut st, serde_json::from_value(json!({})).unwrap()).unwrap();
    let search = |st: &mut McpState| {
        rdy_mcp::search_tools::rdy_search(
            st,
            serde_json::from_value(json!({"like_text":"claim", "sort":null})).unwrap(),
        )
        .unwrap()
    };
    let ranked_before = search(&mut st);
    assert!(
        ranked_before["matches"]
            .as_array()
            .is_some_and(|m| !m.is_empty())
    );
    let _ = query(&mut st, json!({"query":"type = claim | count by type"})).unwrap();
    let after =
        rdy_mcp::tools::rdy_schema(&mut st, serde_json::from_value(json!({})).unwrap()).unwrap();
    assert_eq!(before, after);
    assert_eq!(ranked_before, search(&mut st));
    assert!(after["filter"].is_string());
    assert!(after["checks"]["rules"].is_object());
    // A loaded guest that traps on claim checks must not run during query reads.
    let (dir, old) = project();
    drop(old);
    let trap = include_str!("../../fixtures/wasm/trap.b64").trim();
    rdy_qa::packs::use_pack(
        dir.path(),
        "qly4-trap",
        &format!(
            "name: qly4-trap\nversion: \"1\"\nextends: rdy-standard\nrules:\n  - name: claim-trap\n    select: type = claim\n    module: {trap}\n    severity: advisory\n    message: trap\n    fix: fix trap\n"
        ),
        "",
    );
    let mut engine = Rdy::open(dir.path()).unwrap();
    rdy_qa::fixtures::write(&mut engine, "work", json!([
        {"op":"create", "type":"doc", "id":"$d", "fields":{"name":"trap", "title":"Trap", "doc_type":"page"}},
        {"op":"create", "type":"claim", "parent":"$d", "body":"Read, not check."}
    ])).unwrap();
    let mut trapped = McpState::new(Arc::new(Local::new(engine)));
    rdy_mcp::tools::rdy_session(
        &mut trapped,
        serde_json::from_value(json!({
            "actor":"agent:qly4trap", "run":"read", "role":"reader", "view":"work"
        }))
        .unwrap(),
    )
    .unwrap();
    let row = query(&mut trapped, json!({"query":"type = claim | select id"})).unwrap();
    assert_eq!(row["total"], 1);
    assert!(row.get("checks").is_none(), "{row}");
}

fn refusals() -> Value {
    serde_json::from_str(include_str!("../golden/query-m5c/refusals.json")).unwrap()
}

fn exact_refusal(reply: Reply, expected: &Value) {
    let Reply::ToolError(error) = reply else {
        panic!("expected a tool refusal, got {reply:?}");
    };
    assert_eq!(
        error,
        json!({
            "code": expected["code"], "message": expected["message"],
            "fix": expected["fix"], "issues": []
        })
    );
}

#[test]
fn qly7_all_refusals_match_the_closed_golden() {
    let (dir, r) = project();
    drop(r);
    let mut client = McpClient::start(dir.path());
    client
        .call(
            "rdy_session",
            json!({"actor":"agent:qly7", "run":"golden", "role":"reader", "view":"canon"}),
        )
        .ok();
    let golden = refusals();
    for case in golden["syntax"].as_array().unwrap() {
        let args = json!({"query":case["query"]});
        exact_refusal(client.call("rdy_query", args), case);
    }
    for case in golden["source"].as_array().unwrap() {
        exact_refusal(client.call("rdy_query", case["args"].clone()), case);
    }
    exact_refusal(
        client.call("rdy_query", json!({"query":"type = claim", "page":"bad"})),
        &golden["cursor"],
    );
    exact_refusal(
        client.call(
            "rdy_query",
            json!({"query":"type = claim", "max_tokens":100001}),
        ),
        &golden["tokens"],
    );
}

#[test]
fn qly7_combined_invalid_inputs_follow_the_ruled_precedence() {
    let (dir, r) = project();
    drop(r);
    let mut client = McpClient::start(dir.path());
    // The protocol's session check precedes the tool's token cap.
    let Reply::ToolError(no_session) = client.call("rdy_query", json!({"max_tokens":100001}))
    else {
        panic!("missing session accepted")
    };
    assert_eq!(no_session["code"], "E_NO_SESSION");
    client
        .call(
            "rdy_session",
            json!({"actor":"agent:qly7", "run":"order", "role":"reader", "view":"canon"}),
        )
        .ok();
    let golden = refusals();
    exact_refusal(
        client.call("rdy_query", json!({"max_tokens":100001})),
        &golden["tokens"],
    );
    for args in [
        json!({"query":"type = claim | select", "filter":"type = claim", "page":"bad", "scope":"view:missing"}),
        json!({"query":null, "filter":null, "page":"bad"}),
    ] {
        let expected = if args["filter"].is_string() {
            &golden["source"][1]
        } else {
            &golden["source"][0]
        };
        exact_refusal(client.call("rdy_query", args), expected);
    }
    // Scope precedes syntax; syntax precedes cursor parsing.
    let missing = client.call(
        "rdy_query",
        json!({"query":"type = claim | select", "scope":"view:missing", "page":"bad"}),
    );
    assert_ne!(missing.code(), Some("E_BAD_INPUT"), "{missing:?}");
    exact_refusal(
        client.call(
            "rdy_query",
            json!({"query":"type = claim | select", "page":"bad"}),
        ),
        &golden["syntax"][2],
    );
    exact_refusal(
        client.call("rdy_query", json!({"query":"type = claim", "page":"bad"})),
        &golden["cursor"],
    );
    for args in [
        json!({"query":"type = claim", "qurey":1}),
        json!({"query":null, "other":0}),
    ] {
        let Reply::ToolError(error) = client.call("rdy_query", args) else {
            panic!("unknown parameter accepted")
        };
        assert_eq!(error["code"], "E_BAD_INPUT");
        assert!(error["fix"].as_str().unwrap().contains("query"), "{error}");
    }
}

#[test]
fn qly7_coverage_refuses_every_column_and_filter_read_in_past_scopes() {
    let (dir, mut r) = project();
    rdy_qa::fixtures::write(&mut r, "first", json!([{"op":"create","type":"doc","fields":{"name":"one","title":"One","doc_type":"page"}}])).unwrap();
    let past = rdy_qa::fixtures::land(&mut r, "first").unwrap();
    rdy_qa::fixtures::write(&mut r, "second", json!([{"op":"create","type":"doc","fields":{"name":"two","title":"Two","doc_type":"page"}}])).unwrap();
    rdy_qa::fixtures::land(&mut r, "second").unwrap();
    drop(r);
    let mut client = McpClient::start(dir.path());
    client
        .call(
            "rdy_session",
            json!({"actor":"agent:qly7", "run":"coverage", "role":"reader", "view":"canon"}),
        )
        .ok();
    for query_text in [
        "coverage < 50 | select id",
        "has coverage | count",
        "type = doc | where coverage > 50",
        "type = doc | select coverage",
        "type = doc | count by coverage",
        "type = doc | distinct coverage",
        "type = doc | sort coverage",
        "type = doc | follow out contains | select start.coverage",
    ] {
        let reply = client.call(
            "rdy_query",
            json!({"query":query_text, "scope":format!("landing:{past}")}),
        );
        let Reply::ToolError(e) = reply else {
            panic!("{query_text}: {reply:?}")
        };
        assert_eq!(
            e,
            json!({
                "code":"E_BAD_INPUT", "message":format!("coverage is computed for the current state only, not at landing:{past}"),
                "fix":"ask for canon or a view; coverage over time is not part of rdy core", "issues":[]
            }),
            "{query_text}"
        );
    }
}

#[test]
fn qly7_cursors_refuse_offsets_at_total_and_cross_mode_tokens() {
    let (_dir, mut st, _) = st_with_work(60);
    let text = "type = claim | select id";
    let first = query(&mut st, json!({"query":text, "max_tokens":100})).unwrap();
    let next = first["next"].as_str().expect("a cut page");
    let token = next.split_once(':').unwrap().0;
    let total = first["total"].as_u64().unwrap();
    let golden = refusals();
    for bad in ["bad".to_string(), format!("{token}:{total}")] {
        let e = query(&mut st, json!({"query":text, "page":bad})).unwrap_err();
        assert_eq!(
            json!({"code":e.code,"message":e.message,"fix":e.fix}),
            golden["cursor"]
        );
    }
    let e = query(&mut st, json!({"filter":"type = claim", "page":next})).unwrap_err();
    assert_eq!(
        json!({"code":e.code,"message":e.message,"fix":e.fix}),
        golden["stale"]
    );
    let filter = query(&mut st, json!({"filter":"type = claim", "max_tokens":100})).unwrap();
    let filter_next = filter["next"].as_str().expect("filter cut");
    let e = query(&mut st, json!({"query":text, "page":filter_next})).unwrap_err();
    assert_eq!(
        json!({"code":e.code,"message":e.message,"fix":e.fix}),
        golden["stale"]
    );
    let e = query(
        &mut st,
        json!({"query":"type = claim | select type", "page":next}),
    )
    .unwrap_err();
    assert_eq!(
        json!({"code":e.code,"message":e.message,"fix":e.fix}),
        golden["stale"]
    );
}

fn fanout_id(prefix: char, n: usize) -> String {
    let digits: String = (0..5)
        .rev()
        .map(|shift| rdy_model::CROCKFORD[(n >> (shift * 5)) & 31] as char)
        .collect();
    format!("{prefix}-{digits}")
}

fn fanout(targets: usize) -> (tempfile::TempDir, McpState) {
    let (dir, mut r) = project();
    let mut ops = vec![
        json!({"op":"create","type":"doc","id":"$d","fields":{"name":"fanout","title":"Fanout","doc_type":"page"}}),
        json!({"op":"create","type":"section","id":"$s","parent":"$d","fields":{"title":"Fanout"}}),
    ];
    let hub = fanout_id('p', 500);
    for n in 0..targets {
        ops.push(json!({"op":"create","type":"prose","id":fanout_id('p', 501+n),"parent":"$s","body":"Target."}));
    }
    ops.push(
        json!({"op":"create","type":"prose","id":hub,"parent":"$s","body":"Hub.",
        "links":{"describes":(0..targets).map(|n|fanout_id('p',501+n)).collect::<Vec<_>>()}}),
    );
    for n in 0..500 {
        ops.push(json!({"op":"create","type":"claim","id":fanout_id('c',n),"parent":"$s","body":"Start.","links":{"describes":[hub]}}));
    }
    rdy_qa::fixtures::write(&mut r, "work", Value::Array(ops)).unwrap();
    let mut st = McpState::new(Arc::new(Local::new(r)));
    rdy_mcp::tools::rdy_session(
        &mut st,
        serde_json::from_value(json!({
            "actor":"agent:qly7cap","run":"bounds","role":"reader","view":"work"
        }))
        .unwrap(),
    )
    .unwrap();
    (dir, st)
}

#[test]
fn qly7_public_row_and_step_caps_hold_at_boundary_then_refuse_first_excess() {
    let (_dir, mut st) = fanout(500);
    let text = "type = claim | follow out describes | follow out describes";
    let result = query(&mut st, json!({"query":text,"max_tokens":1000})).unwrap();
    assert_eq!(result["total"], 250_000);
    assert!(result["next"].is_string());
    let exact = format!("{text}{} | limit 247997 | sort id", " | sort id".repeat(12));
    let result = query(&mut st, json!({"query":exact,"max_tokens":1000})).unwrap();
    assert_eq!(result["steps"], 4_000_000);
    assert_eq!(result["total"], 247_997);
    let past = exact.replace("limit 247997", "limit 247998");
    let e = query(&mut st, json!({"query":past})).unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            "E_LIMIT",
            "query used all of its 4000000 steps at stage 17",
            "narrow the first filter, follow fewer hops, or limit rows before a follow"
        )
    );
    let (_dir, mut st) = fanout(501);
    let e = query(&mut st, json!({"query":text})).unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            "E_LIMIT",
            "query holds more than 250000 rows after stage 3",
            "narrow the first filter, follow fewer hops, or limit rows before a follow"
        )
    );
}
