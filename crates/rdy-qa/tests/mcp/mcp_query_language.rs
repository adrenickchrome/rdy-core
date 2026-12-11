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
    // The process-backed stdio tool uses the same persisted state and session view.
    drop(st);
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
