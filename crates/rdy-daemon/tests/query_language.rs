//! qly4: daemon query mode keeps the existing whole filter reply.
use rdy_daemon::{OpContext, dispatch};
use rdy_engine::engine::{Engine, Local, write_typed};
use rdy_engine::{Rdy, Scope, Session, WriteRequest};
use rdy_model::Role;
use serde_json::{Value, json};

fn world() -> (tempfile::TempDir, Local, Session) {
    let dir = tempfile::tempdir().unwrap();
    let r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let engine = Local::new(r);
    let session = Session::human("human:qly4".into(), Role::Writer).unwrap();
    let writer = session.clone();
    write_typed(&engine, move |r| {
        r.write(&writer, WriteRequest {
            view: "work".into(),
            ops: serde_json::from_value(json!([
                {"op":"create","type":"doc","id":"$d","fields":{"name":"query","title":"Query","doc_type":"page"}},
                {"op":"create","type":"claim","id":"$a","parent":"$d","body":"A claim."},
                {"op":"create","type":"claim","id":"$b","parent":"$d","body":"B claim."}
            ])).unwrap(),
            justification: None,
            message: String::new(),
        })
    }).unwrap();
    (dir, engine, session)
}

fn call(
    e: &Local,
    s: &Session,
    dir: &std::path::Path,
    args: Value,
) -> Result<Value, rdy_engine::RdyError> {
    dispatch(
        &OpContext {
            engine: e,
            session: s,
            human: "human:qly4",
            cwd: dir,
            agent: &rdy_engine::signing_crypto::UnavailableAgent,
        },
        "query",
        args,
    )
}

#[test]
fn qly4_daemon_query_accepts_exactly_one_source() {
    let (dir, e, s) = world();
    for (args, message) in [
        (json!({}), "rdy_query needs filter or query"),
        (
            json!({"filter":"type = claim", "query":"type = claim"}),
            "give filter or query, not both",
        ),
    ] {
        let err = call(&e, &s, dir.path(), args).unwrap_err();
        assert_eq!(
            (err.code, err.message.as_str(), err.fix.as_str()),
            (
                "E_BAD_INPUT",
                message,
                "pass filter to select blocks, or query to get rows"
            )
        );
    }
    assert!(
        call(
            &e,
            &s,
            dir.path(),
            json!({"query":"type = claim", "qurey":1})
        )
        .is_err()
    );
}

#[test]
fn qly4_daemon_query_rows_are_whole_and_have_no_token_cut() {
    let (dir, e, s) = world();
    let got = call(
        &e,
        &s,
        dir.path(),
        json!({"query":"type = claim | select id type", "scope":"work"}),
    )
    .unwrap();
    let expected = e
        .read()
        .query_rows(&Scope::View("work".into()), "type = claim | select id type")
        .unwrap();
    assert_eq!(got, serde_json::to_value(expected).unwrap());
    assert_eq!(got["rows"].as_array().unwrap().len(), 2);
    assert!(got.get("next").is_none());
    assert!(
        call(
            &e,
            &s,
            dir.path(),
            json!({"query":"type = claim", "max_tokens":1})
        )
        .is_err()
    );
}

#[test]
fn qly4_daemon_filter_reply_and_query_scope_defaults_stay_equal() {
    let (dir, e, s) = world();
    let old = call(&e, &s, dir.path(), json!({"filter":"type = claim"})).unwrap();
    assert_eq!(
        old,
        serde_json::to_value(e.read().query(&Scope::Canon, "type = claim").unwrap()).unwrap()
    );
    let got = call(&e, &s, dir.path(), json!({"query":"type = claim"})).unwrap();
    assert_eq!(got["total"], old["total"]);
    assert_eq!(
        call(
            &e,
            &s,
            dir.path(),
            json!({"query":"type = claim", "scope":"work"})
        )
        .unwrap()["total"],
        2
    );
}

#[test]
fn qly7_daemon_query_refusals_match_engine_codes_and_texts() {
    let (dir, e, s) = world();
    let golden: Value = serde_json::from_str(include_str!(
        "../../rdy-qa/tests/golden/query-m5c/refusals.json"
    ))
    .unwrap();
    for case in golden["syntax"].as_array().unwrap() {
        let text = case["query"].as_str().unwrap();
        let daemon = call(&e, &s, dir.path(), json!({"query":text})).unwrap_err();
        let engine = e.read().query_rows(&Scope::Canon, text).unwrap_err();
        assert_eq!(
            (daemon.code, daemon.message.as_str(), daemon.fix.as_str()),
            (engine.code, engine.message.as_str(), engine.fix.as_str()),
            "{text}"
        );
        assert_eq!(daemon.code, case["code"], "{text}");
        assert_eq!(daemon.message, case["message"], "{text}");
        assert_eq!(daemon.fix, case["fix"], "{text}");
    }
    for case in golden["source"].as_array().unwrap() {
        let err = call(&e, &s, dir.path(), case["args"].clone()).unwrap_err();
        assert_eq!(err.code, case["code"]);
        assert_eq!(err.message, case["message"]);
        assert_eq!(err.fix, case["fix"]);
    }
    // Source exclusivity precedes scope and parse; scope precedes parse.
    let err = call(
        &e,
        &s,
        dir.path(),
        json!({"query":"type = claim | select", "filter":"type = claim", "scope":"view:missing"}),
    )
    .unwrap_err();
    assert_eq!(err.message, golden["source"][1]["message"]);
    let err = call(
        &e,
        &s,
        dir.path(),
        json!({"query":"type = claim | select", "scope":"view:missing"}),
    )
    .unwrap_err();
    assert_ne!(err.message, golden["syntax"][2]["message"]);
    let err = call(
        &e,
        &s,
        dir.path(),
        json!({"query":"type = claim", "qurey":"type = claim"}),
    )
    .unwrap_err();
    assert_eq!(err.code, "E_BAD_INPUT");
    assert!(err.message.contains("qurey"), "{err}");
}
