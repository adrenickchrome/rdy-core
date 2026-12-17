//! rpl38: `rdy_read` and `rdy_search` return the reply of the engine's builders
//! (`rdy_engine::tool_reads`), the one the adapter returns too. `rdy_overview`, `rdy_query`,
//! `rdy_tags` and `rdy_log` do the same, and so do `rdy_links`, `rdy_trace` and `rdy_brief`.

use rdy_engine::brief::BriefRegistry;
use rdy_engine::engine::{Local, open_report_json};
use rdy_engine::search::{SearchFilters, SearchQuery};
use rdy_engine::tool_reads::{
    self, BriefInput, LinksInput, LogInput, OverviewHost, QueryInput, TraceInput,
};
use rdy_engine::{Rdy, Scope, Session, SessionKind, WriteRequest};
use rdy_mcp::search_tools::rdy_search;
use rdy_mcp::tools::*;
use rdy_mcp::view_tools::rdy_log;
use rdy_model::foreign::{
    ForeignDerived, ForeignEntry, ForeignEvent, ForeignPublication, ForeignSource, ForeignVersion,
    selection_identity,
};
use rdy_model::{Block, BlockId, Hash, RepoId, Role};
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
        // D-S033V: a search that names no budget reads within 1,000 tokens
        Some(1000),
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

    // overview: two levels by default (D-S033V), the depth it names, and cut to a small budget
    for scope in ["canon", "tag:v1.0.0"] {
        for max in [None, Some(900)] {
            for depth in [None, Some(1), Some(32)] {
                let got = rdy_overview(
                    &mut st,
                    params(json!({"scope": scope, "max_tokens": max, "depth": depth})),
                );
                // an overview that names no budget reads within 1,000 tokens
                let want_max = max.or(Some(1000));
                let open = tool_reads::OverviewTree {
                    path: None,
                    depth: Some(depth.unwrap_or(2)),
                };
                let want = tool_reads::overview_reply_in(
                    &state,
                    &view,
                    &Some(scope.into()),
                    want_max,
                    &host,
                    &open,
                );
                assert_eq!(
                    bare(got.unwrap()),
                    want.unwrap(),
                    "overview {scope} {max:?} {depth:?}"
                );
            }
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
    // (scope, the tool's budget, the builder's budget, whether the change list is cut); a tool
    // call that names no budget reads within 1,000 tokens (D-S033V)
    let cases = [
        ("canon", Some(4000), Some(4000), Some(false)),
        ("canon", None, Some(1000), None),
        ("tag:v1.0.0", Some(600), Some(600), Some(true)),
    ];
    for (scope, max, want_max, cut) in cases {
        let mut got = log(&mut st, json!({"landing": landings[0], "max_tokens": max}));
        let want = built(
            scope,
            LogInput {
                landing: Some(&landings[0]),
                max_tokens: want_max,
                ..Default::default()
            },
        );
        let next = got["diff"].as_object_mut().unwrap().remove("next");
        assert_eq!(next.as_ref().and_then(Value::as_str), want.next.as_deref());
        if let Some(cut) = cut {
            assert_eq!(next.is_some(), cut, "{scope}");
        }
        assert_eq!(bare(got), want.reply, "log landing {scope}");
    }
}

/// The repo that the linked fixture's link `core` reads.
const CITED: RepoId = RepoId([7; 16]);
const PROFILE: &str = "pf-AGNT1";

/// Writes `ops` in view `view`, lands it and returns the created ids by name.
fn land_ops(r: &mut Rdy, view: &str, ops: Value) -> Value {
    let written = r
        .write(
            &core_session(Role::Writer),
            WriteRequest {
                view: view.into(),
                ops: serde_json::from_value(ops).unwrap(),
                justification: None,
                message: "r65011".into(),
            },
        )
        .unwrap();
    let p = r
        .propose(
            &core_session(Role::Writer),
            view,
            view,
            Some("test summary"),
        )
        .unwrap();
    r.land(&core_session(Role::Approver), &p.id).unwrap();
    serde_json::to_value(written).unwrap()["created"].clone()
}

fn cited_decision(statement: &str) -> Block {
    Block {
        id: BlockId::parse("d-FRGNX").unwrap(),
        block_type: "decision".into(),
        parent: None,
        order: "V".into(),
        fields: [("statement", statement), ("status", "accepted")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), rdy_model::FieldValue::Str(v.into())))
            .collect(),
        body: String::new(),
        links: Default::default(),
        pins: Default::default(),
        foreign: Default::default(),
        read_identity: None,
    }
}

/// Delivers `block` to the link `link` and publishes the state after it: an addition when
/// `prev` is none, else a change. Returns the entry.
fn deliver(r: &mut Rdy, link: &str, prev: Option<Hash>, block: &Block) -> Hash {
    let version = ForeignVersion {
        id: block.id.clone(),
        version: block.version_hash(),
        content: Hash::of(format!("{:?}", block.fields).as_bytes()),
        encoding: 0,
        derived: ForeignDerived::default(),
    };
    let selection = [(block.id.clone(), block.version_hash())]
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    let (added, changed) = match prev {
        None => (vec![version], vec![]),
        Some(_) => (vec![], vec![version]),
    };
    let entry = ForeignEntry {
        repo: CITED,
        source: ForeignSource::Link {
            link: link.into(),
            site: "hub.example".into(),
            at_ms: 1_760_000_000_000,
        },
        event: ForeignEvent::Delivery {
            prev,
            publication: ForeignPublication {
                tag: "v1".into(),
                profile: PROFILE.into(),
                profile_version: None,
            },
            set: None,
            added,
            changed,
            removed: vec![],
            shells: vec![],
            selection: selection_identity(selection.iter()).unwrap(),
        },
    };
    let head = r
        .store_mut()
        .put_foreign(&entry, std::slice::from_ref(block))
        .unwrap();
    r.publish_after_foreign_for_tests().unwrap();
    head
}

/// A project with a repo link and a decision at `v1.0.0`, a citation of the link's delivery at
/// `v2.0.0`, a later delivery that leaves the citation behind, and one more landing; and a
/// session of `agent:designer`.
struct Linked {
    _dir: tempfile::TempDir,
    st: McpState,
    doc: String,
    claim: String,
    decision: String,
    citing: String,
}

fn linked() -> Linked {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let first = land_ops(
        &mut r,
        "w1",
        json!([
            {"op": "create", "type": "doc", "id": "$doc", "fields": {"title": "Guide", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$doc", "fields": {"title": "Rules"}},
            {"op": "create", "type": "repo_link", "id": "$core", "parent": "$doc",
             "fields": {"alias": "core", "repo": CITED.to_string(), "profile": PROFILE}},
            {"op": "create", "type": "decision", "id": "$d", "parent": "$s",
             "fields": {"statement": "Keep a ledger.", "status": "proposed"}},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "The ledger is kept.",
             "links": {"decided_by": ["$d"]}}
        ]),
    );
    let id = |name: &str| first[name].as_str().unwrap().to_string();
    r.tag(&core_session(Role::Approver), "v1.0.0", None, None)
        .unwrap();
    let x = cited_decision("Use X.");
    let head = deliver(&mut r, &id("$core"), None, &x);
    let section = id("$s");
    let second = land_ops(
        &mut r,
        "w2",
        json!([{"op": "create", "type": "claim", "id": "$f", "parent": section,
                "body": "Follow {{core:d-FRGNX}}."}]),
    );
    r.tag(&core_session(Role::Approver), "v2.0.0", None, None)
        .unwrap();
    deliver(
        &mut r,
        &id("$core"),
        Some(head),
        &cited_decision("Use X, now."),
    );
    landed(&mut r, "w3", "Later", 3);
    let mut st = McpState::new(std::sync::Arc::new(Local::new(r)));
    rdy_session(
        &mut st,
        serde_json::from_value(
            json!({"actor": "agent:designer", "run": "run-7", "role": "writer"}),
        )
        .unwrap(),
    )
    .unwrap();
    Linked {
        doc: id("$doc"),
        claim: id("$c"),
        decision: id("$d"),
        citing: second["$f"].as_str().unwrap().to_string(),
        _dir: dir,
        st,
    }
}

fn triple(e: rdy_engine::RdyError) -> (&'static str, String, String) {
    (e.code, e.message, e.fix)
}

/// The id, scope, depth, detail and budget of one trace call.
type TraceCase<'a> = (
    &'a str,
    Option<&'a str>,
    Option<i64>,
    Option<bool>,
    Option<usize>,
);

#[test]
fn r65011_library_reads_equal_the_mcp_tools() {
    let mut w = linked();
    let state = w.st.engine.read();
    let view = "run-7";
    let scoped = |s: &str| Some(s.to_string());

    // links: the tool reads canon, and so does the builder with no scope and with canon
    let ops: [(Option<&str>, Option<&str>); 5] = [
        (None, None),
        (Some("list"), None),
        (Some("show"), Some("core")),
        (Some("refs"), None),
        (Some("refs"), Some("core")),
    ];
    for (op, alias) in ops {
        let got = rdy_links(&mut w.st, params(json!({"op": op, "alias": alias}))).unwrap();
        let input = LinksInput { op, alias };
        for scope in [None, scoped("canon")] {
            let want = tool_reads::links_reply(&state, &scope, &input).unwrap();
            assert_eq!(bare(got.clone()), want, "links {op:?} {alias:?}");
        }
    }
    let refused: [(Option<&str>, Option<&str>); 4] = [
        (Some("list"), Some("core")),
        (Some("show"), None),
        (Some("show"), Some("nope")),
        (Some("drop"), None),
    ];
    for (op, alias) in refused {
        let got = rdy_links(&mut w.st, params(json!({"op": op, "alias": alias})));
        let want = tool_reads::links_reply(&state, &None, &LinksInput { op, alias });
        assert_eq!(triple(got.unwrap_err()), triple(want.unwrap_err()));
    }
    // at a tag the builder reads that landing's links: nothing cites the link at v1.0.0
    let refs = LinksInput {
        op: Some("refs"),
        alias: None,
    };
    let at = |scope: &str| tool_reads::links_reply(&state, &scoped(scope), &refs).unwrap();
    assert_eq!(at("tag:v1.0.0")["repos"], json!([]));
    assert_eq!(at("tag:v2.0.0")["repos"][0]["alias"], json!("core"));

    // trace: whole, with detail, cut, and under a pin
    let pinned = format!("{}@v1.0.0", w.claim);
    let traces: Vec<TraceCase> = vec![
        (&w.claim, Some("canon"), None, None, None),
        (&w.claim, Some("tag:v1.0.0"), Some(1), Some(true), None),
        (
            &w.decision,
            Some("tag:v2.0.0"),
            Some(8),
            Some(true),
            Some(60),
        ),
        (&w.citing, None, None, None, None),
        (&pinned, None, None, None, None),
    ];
    for (id, scope, depth, detail, max_tokens) in traces {
        let got = rdy_trace(
            &mut w.st,
            params(json!({"id": id, "scope": scope, "depth": depth, "detail": detail, "max_tokens": max_tokens})),
        )
        .unwrap();
        let want = tool_reads::trace_reply(
            &state,
            view,
            &scope.map(String::from),
            &TraceInput {
                id,
                depth,
                detail,
                max_tokens,
            },
        )
        .unwrap();
        assert_eq!(bare(got), want, "trace {id} {scope:?}");
    }
    for (id, scope, depth) in [
        (w.citing.as_str(), "tag:v1.0.0", None),
        (w.claim.as_str(), "canon", Some(0)),
        (pinned.as_str(), "tag:v2.0.0", None),
    ] {
        let got = rdy_trace(
            &mut w.st,
            params(json!({"id": id, "scope": scope, "depth": depth})),
        );
        let want = tool_reads::trace_reply(
            &state,
            view,
            &scoped(scope),
            &TraceInput {
                id,
                depth,
                ..Default::default()
            },
        );
        assert_eq!(triple(got.unwrap_err()), triple(want.unwrap_err()));
    }

    // brief: by ids and by path, whole and cut; with a registry the builder's reply is the
    // tool's, and without one it is the tool's less the token and the cursor
    let registry = BriefRegistry::new(16);
    let mut paged = 0;
    for scope in ["canon", "tag:v1.0.0", "tag:v2.0.0"] {
        for (ids, path, max) in [
            (Some(vec![w.claim.clone()]), None, None),
            (None, Some(w.doc.clone()), None),
            (None, Some(w.doc.clone()), Some(200)),
        ] {
            let got = rdy_brief(
                &mut w.st,
                params(json!({"ids": ids, "path": path, "scope": scope, "max_tokens": max})),
            )
            .unwrap();
            let input = BriefInput {
                ids: ids.as_deref(),
                path: path.as_deref(),
                max_tokens: max,
                ..Default::default()
            };
            let want =
                tool_reads::brief_reply(&state, view, &scoped(scope), &input, Some(&registry))
                    .unwrap();
            assert_eq!(got.get("next"), want.get("next"), "{scope} {max:?}");
            assert_eq!(
                bare(got.clone()),
                bare(want.clone()),
                "brief {scope} {max:?}"
            );
            let library =
                tool_reads::brief_reply(&state, view, &scoped(scope), &input, None).unwrap();
            let mut tokenless = bare(got.clone());
            assert!(
                tokenless["base"]
                    .as_object_mut()
                    .unwrap()
                    .remove("token")
                    .is_some()
            );
            assert_eq!(library, tokenless, "brief {scope} {max:?}");

            // the page after a cut briefing, through both
            let Some(next) = got.get("next").and_then(Value::as_str) else {
                continue;
            };
            let got = rdy_brief(&mut w.st, params(json!({"page": next, "scope": scope}))).unwrap();
            let want = tool_reads::brief_reply(
                &state,
                view,
                &scoped(scope),
                &BriefInput {
                    page: Some(next),
                    ..Default::default()
                },
                Some(&registry),
            )
            .unwrap();
            assert_eq!(bare(got), bare(want), "brief page {scope}");
            paged += 1;
        }
    }
    assert!(paged > 0, "no briefing was cut");
    for (ids, path) in [(None, None), (Some(vec!["c-ZZZZZ".to_string()]), None)] {
        let got = rdy_brief(&mut w.st, params(json!({"ids": ids, "path": path})));
        let want = tool_reads::brief_reply(
            &state,
            view,
            &None,
            &BriefInput {
                ids: ids.as_deref(),
                path,
                ..Default::default()
            },
            None,
        );
        assert_eq!(triple(got.unwrap_err()), triple(want.unwrap_err()));
    }
}
