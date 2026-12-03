//! rpl38: `rdy_read` and `rdy_search` return the reply of the engine's builders
//! (`rdy_engine::tool_reads`), the one the adapter returns too. `rdy_overview`, `rdy_query`,
//! `rdy_tags` and `rdy_log` do the same.

use rdy_engine::engine::{Local, open_report_json};
use rdy_engine::search::{SearchFilters, SearchQuery};
use rdy_engine::tool_reads::{self, LogInput, OverviewHost, QueryInput};
use rdy_engine::{Rdy, Scope, Session, SessionKind, WriteRequest};
use rdy_mcp::search_tools::rdy_search;
use rdy_mcp::tools::*;
use rdy_mcp::view_tools::rdy_log;
use rdy_model::Role;
use serde_json::{Value, json};

fn project() -> (tempfile::TempDir, McpState, Value) {
    let dir = tempfile::tempdir().unwrap();
    let rdy = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let mut st = McpState::new(std::sync::Arc::new(Local::new(rdy)));
    rdy_session(
        &mut st,
        serde_json::from_value(
            json!({"actor": "agent:designer", "run": "run-7", "role": "writer"}),
        )
        .unwrap(),
    )
    .unwrap();
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$doc", "fields": {"title": "Identity", "doc_type": "page"}}),
        json!({"op": "create", "type": "section", "id": "$s", "parent": "$doc", "fields": {"title": "Terms"}}),
        json!({"op": "create", "type": "term", "id": "$t", "parent": "$s", "fields": {"name": "Ledger"}, "body": "Balances."}),
    ];
    for i in 0..40 {
        ops.push(json!({"op": "create", "type": "claim", "parent": "$s", "body": format!("Claim {i} uses the {{{{$t}}}} and says ledger text. {}", "x".repeat(200))}));
    }
    let seeded = rdy_write(
        &mut st,
        serde_json::from_value(json!({ "ops": ops })).unwrap(),
    )
    .unwrap();
    (dir, st, seeded)
}

#[test]
fn rpl38_mcp_read_and_search_use_the_engine_reply() {
    let (_d, mut st, seeded) = project();
    let doc = seeded["created"]["$doc"].as_str().unwrap().to_string();
    let state = st.engine.read();

    // an uncut read, in each format, and a pattern read
    for (format, pattern) in [
        ("compact", None),
        ("markdown", None),
        ("yaml", None),
        ("compact", Some("ledger")),
    ] {
        let mut args =
            json!({"id": doc, "scope": "run-7", "format": format, "max_tokens": 100_000});
        if let Some(p) = pattern {
            args["pattern"] = json!(p);
        }
        let got = rdy_read(&mut st, serde_json::from_value(args).unwrap()).unwrap();
        let entries = tool_reads::read_entries(
            &state,
            &doc,
            "run-7",
            &Some("run-7".into()),
            format,
            pattern,
        )
        .unwrap();
        let token = got
            .get("next")
            .map_or_else(String::new, |n| n.as_str().unwrap().to_string());
        assert!(token.is_empty(), "the read is not cut");
        let q = json!({"id": doc});
        let want = tool_reads::read_page(&entries, &entries.token(&q), 0, Some(100_000));
        assert_eq!(got, want, "{format} {pattern:?}");
    }

    // a cut read: same page, same cursor
    let cut = rdy_read(
        &mut st,
        serde_json::from_value(json!({"id": doc, "scope": "run-7", "max_tokens": 500})).unwrap(),
    )
    .unwrap();
    assert_eq!(cut["truncated"], json!(true));
    let next = cut["next"].as_str().unwrap();
    let token = next.split(':').next().unwrap();
    let entries = tool_reads::read_entries(
        &state,
        &doc,
        "run-7",
        &Some("run-7".into()),
        "compact",
        None,
    )
    .unwrap();
    assert_eq!(cut, tool_reads::read_page(&entries, token, 0, Some(500)));

    // search
    let got = rdy_search(
        &mut st,
        serde_json::from_value(json!({"query": "ledger", "scope": "run-7"})).unwrap(),
    )
    .unwrap();
    let want = tool_reads::search_reply(
        &state,
        &Scope::View("run-7".into()),
        &SearchQuery {
            text: "ledger".into(),
            regex: false,
            ignore_case: false,
            filters: SearchFilters::default(),
        },
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(got, want);
}

fn core_session(role: Role) -> Session {
    Session {
        actor: if role == Role::Approver {
            "human:founder".into()
        } else {
            "agent:a".into()
        },
        run: None,
        role,
        kind: SessionKind::Human,
    }
}

/// Writes a doc with a section and `claims` claims in view `view` and lands it.
fn landed(r: &mut Rdy, view: &str, title: &str, claims: usize) -> String {
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$doc", "fields": {"title": title, "doc_type": "page"}}),
        json!({"op": "create", "type": "section", "id": "$s", "parent": "$doc", "fields": {"title": "Terms"}}),
    ];
    for i in 0..claims {
        ops.push(json!({"op": "create", "type": "claim", "parent": "$s", "body": format!("{title} claim {i}.")}));
    }
    r.write(
        &core_session(Role::Writer),
        WriteRequest {
            view: view.into(),
            ops: serde_json::from_value(Value::Array(ops)).unwrap(),
            justification: None,
            message: "r6509".into(),
        },
    )
    .unwrap();
    let p = r
        .propose(
            &core_session(Role::Writer),
            view,
            title,
            Some("test summary"),
        )
        .unwrap();
    r.land(&core_session(Role::Approver), &p.id).unwrap()
}

/// Three landings with a tag at the first and the second, and a session of `agent:designer`.
fn released() -> (tempfile::TempDir, McpState, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let l1 = landed(&mut r, "w1", "First", 30);
    r.tag(&core_session(Role::Approver), "v1.0.0", None, None)
        .unwrap();
    let l2 = landed(&mut r, "w2", "Second", 5);
    r.tag(&core_session(Role::Approver), "v2.0.0", None, None)
        .unwrap();
    let l3 = landed(&mut r, "w3", "Third", 5);
    let mut st = McpState::new(std::sync::Arc::new(Local::new(r)));
    rdy_session(
        &mut st,
        serde_json::from_value(
            json!({"actor": "agent:designer", "run": "run-7", "role": "writer"}),
        )
        .unwrap(),
    )
    .unwrap();
    (dir, st, vec![l1, l2, l3])
}

/// A reply less the two transport members.
fn bare(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.remove("reminder");
        o.remove("next");
    }
    v
}

fn params<T: serde::de::DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

#[test]
fn r6509_library_reads_equal_the_mcp_tools() {
    let (_d, mut st, landings) = released();
    let state = st.engine.read();
    let view = "run-7".to_string();
    let host = OverviewHost {
        session: Some(("agent:designer".into(), view.clone())),
        daemon: None,
        open_report: Some(open_report_json(&st.engine.open_report())),
        mcp_http: None,
        outside_tokens: 0,
    };

    // overview: whole, and cut to a small budget
    for scope in ["canon", "tag:v1.0.0"] {
        for max in [None, Some(900)] {
            let got = rdy_overview(&mut st, params(json!({"scope": scope, "max_tokens": max})));
            let want = tool_reads::overview_reply(&state, &view, &Some(scope.into()), max, &host);
            assert_eq!(
                bare(got.unwrap()),
                want.unwrap(),
                "overview {scope} {max:?}"
            );
        }
    }

    // query: whole, a first page and the page after it
    for scope in ["canon", "tag:v1.0.0"] {
        let mut page: Option<String> = None;
        let mut pages = 0;
        for max in [None, Some(300), Some(300)] {
            let got = rdy_query(
                &mut st,
                params(json!({"filter": "type = claim", "scope": scope, "max_tokens": max, "page": page})),
            )
            .unwrap();
            let want = tool_reads::query_reply(
                &state,
                &view,
                &Some(scope.into()),
                &QueryInput {
                    filter: "type = claim",
                    page: page.as_deref(),
                    max_tokens: max,
                },
            )
            .unwrap();
            assert_eq!(
                got.get("next").and_then(Value::as_str),
                want.next.as_deref(),
                "{scope} {max:?}"
            );
            assert!(want.reply.get("next").is_none());
            assert_eq!(bare(got), want.reply, "query {scope} {max:?}");
            page = want.next;
            pages += usize::from(page.is_some());
        }
        assert!(pages > 0, "{scope}: no query page was cut");
    }

    // tags: the same at every scope
    let got = rdy_tags(&mut st, params(json!({}))).unwrap();
    assert_eq!(got["versions"].as_array().unwrap().len(), 2);
    for scope in ["canon", "tag:v1.0.0"] {
        let want = tool_reads::tags_reply(&state, &Some(scope.into())).unwrap();
        assert_eq!(bare(got.clone()), want, "tags {scope}");
    }

    // log: canon is the tool's own; a tag's chain is the tool's rows from that landing down
    let log = |st: &mut McpState, v: Value| rdy_log(st, params(v)).unwrap();
    let built = |scope: &str, input: LogInput| {
        tool_reads::log_reply(&state, &Some(scope.into()), &input).unwrap()
    };
    let all = log(&mut st, json!({}));
    assert_eq!(all.as_array().unwrap().len(), 3);
    assert_eq!(bare(all.clone()), built("canon", LogInput::default()).reply);
    assert_eq!(
        built("tag:v1.0.0", LogInput::default()).reply,
        json!([all[2].clone()])
    );
    assert_eq!(
        built("tag:v2.0.0", LogInput::default()).reply,
        json!([all[1].clone(), all[2].clone()])
    );
    assert_eq!(
        bare(log(&mut st, json!({"since": "tag:v1.0.0", "limit": 1}))),
        built(
            "canon",
            LogInput {
                since: Some("tag:v1.0.0"),
                limit: Some(1),
                ..Default::default()
            }
        )
        .reply
    );
    assert_eq!(
        bare(log(&mut st, json!({"max_tokens": 150}))),
        built(
            "canon",
            LogInput {
                max_tokens: Some(150),
                ..Default::default()
            }
        )
        .reply
    );
    // one landing and its change list, cut so the diff carries a cursor
    for (scope, max) in [("canon", None), ("tag:v1.0.0", Some(600))] {
        let mut got = log(&mut st, json!({"landing": landings[0], "max_tokens": max}));
        let want = built(
            scope,
            LogInput {
                landing: Some(&landings[0]),
                max_tokens: max,
                ..Default::default()
            },
        );
        let next = got["diff"].as_object_mut().unwrap().remove("next");
        assert_eq!(next.as_ref().and_then(Value::as_str), want.next.as_deref());
        assert_eq!(next.is_some(), max.is_some(), "{scope}");
        assert_eq!(bare(got), want.reply, "log landing {scope}");
    }
}
