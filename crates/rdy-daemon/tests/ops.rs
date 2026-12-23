//! ctl2, the read half: each op reads one snapshot; paths resolve against the session cwd;
//! status reports the open and quarantine files; errors carry the M1 shape.
use rdy_daemon::{ErrorReply, OPS, OpContext, clean_quarantine, dispatch, quarantine};
use rdy_engine::engine::{Engine, Local, write_typed};
use rdy_engine::{E_BAD_INPUT, Rdy, RdyError, Scope, Session, WriteRequest};
use rdy_model::Role;
use serde_json::{Value, json};

mod common;

fn project() -> (tempfile::TempDir, Local) {
    let dir = tempfile::tempdir().unwrap();
    let r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    (dir, Local::new(r))
}

fn human() -> Session {
    Session::human("human:t".into(), Role::Writer).unwrap()
}

fn doc(e: &Local, name: &str) -> Value {
    let name = name.to_string();
    write_typed(e, move |r| {
        let ops = serde_json::from_value(json!([{"op": "create", "type": "doc", "id": "$d", "fields": {"name": name, "title": "D", "doc_type": "page"}}])).unwrap();
        r.write(&human(), WriteRequest { view: "work".into(), ops, justification: None, message: String::new() })
    })
    .unwrap()
}

fn cx<'a>(e: &'a dyn Engine, s: &'a Session, cwd: &'a std::path::Path) -> OpContext<'a> {
    OpContext {
        engine: e,
        session: s,
        human: "human:t",
        cwd,
        agent: &rdy_engine::signing_crypto::UnavailableAgent,
    }
}

#[test]
fn ctl2_ops_are_named_and_an_unknown_op_names_them() {
    assert_eq!(OPS.len(), 74);
    assert_eq!(OPS[0], "session");
    let impact = OPS.iter().position(|o| *o == "impact").unwrap();
    assert_eq!(
        &OPS[impact + 1..impact + 3],
        ["trace", "suspects"],
        "rf12: trace follows impact"
    );
    let brief = OPS.iter().position(|o| *o == "brief").unwrap();
    assert_eq!(
        OPS[brief + 1],
        "instructions",
        "ain4: instructions follows brief"
    );
    let search = OPS.iter().position(|o| *o == "search").unwrap();
    assert_eq!(
        &OPS[search + 1..search + 3],
        ["diff", "query"],
        "dq7: diff and query follow search"
    );
    let new_doc = OPS.iter().position(|o| *o == "new_doc").unwrap();
    assert_eq!(
        OPS[new_doc + 1],
        "new_profile",
        "pub5: new_profile follows new_doc"
    );
    assert_eq!(
        &OPS[new_doc + 2..new_doc + 4],
        ["new_finding", "new_source"],
        "rf5: new_finding then new_source follow new_profile"
    );
    assert_eq!(
        OPS[new_doc + 4],
        "new_instruction",
        "ain5: new_instruction follows new_source"
    );
    assert_eq!(
        OPS[new_doc + 5],
        "new_repo_link",
        "rpl31: new_repo_link follows new_instruction"
    );
    assert_eq!(OPS[brief + 2], "links", "rpl31: links follows instructions");
    let edit_block = OPS.iter().position(|o| *o == "edit_block").unwrap();
    assert_eq!(
        OPS[edit_block + 1],
        "adopt_upstream",
        "rpl31: adopt_upstream follows edit_block"
    );
    let fsck = OPS.iter().position(|o| *o == "fsck").unwrap();
    assert_eq!(OPS[fsck + 1], "compact", "mh7: compact follows fsck");
    let render = OPS.iter().position(|o| *o == "render").unwrap();
    assert_eq!(
        OPS[render + 1],
        "publication_check",
        "pub9: publication_check follows render"
    );
    let answer = OPS.iter().position(|o| *o == "answer").unwrap();
    assert_eq!(
        &OPS[answer - 3..answer],
        ["plan", "reaffirm", "repin"],
        "cp11: plan, reaffirm and repin come immediately before answer"
    );
    assert_eq!(
        &OPS[answer + 1..],
        [
            "sign",
            "key_show",
            "remote",
            "key_bind",
            "key_retire",
            "key_revoke",
            "publish",
            "hook",
            "push",
            "pull",
            "restore"
        ],
        "sig9: sign and key_show follow answer; hsa9: remote, key_bind, key_retire and key_revoke follow key_show; hpb15: publish follows key_revoke; m4a2: hook follows publish; scc8: push and pull follow hook, then restore"
    );
    let resolve = OPS.iter().position(|o| *o == "resolve").unwrap();
    assert_eq!(
        &OPS[resolve + 1..resolve + 3],
        ["review", "wc_put_blob"],
        "ck8: review follows resolve"
    );
    let export = OPS.iter().position(|o| *o == "export").unwrap();
    assert_eq!(OPS[export + 1], "dump", "dl7: dump follows export");
    assert_eq!(OPS[export + 2], "clone", "ec12: clone follows dump");
    assert_eq!(OPS[export + 3], "redact");
    let (d, e) = project();
    let s = human();
    let err = dispatch(&cx(&e, &s, d.path()), "frobnicate", json!({})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT);
    assert!(
        err.fix.contains("status") && err.fix.contains("approve"),
        "{err}"
    );
    assert!(
        err.fix
            .split(", ")
            .any(|o| o.trim_start_matches("one of: ") == "rule"),
        "rtc4: the unknown-op fix names rule: {err}"
    );
    // scc8: push, pull and restore take their own strict arguments, refused before any
    // config is read
    for (op, args) in [
        ("push", json!({"remote": "shared", "tag": "v1"})),
        ("pull", json!({"views": "not a list"})),
        ("restore", json!({"dump": "a.rdydump", "force": true})),
        ("restore", json!({"remote": "shared"})),
    ] {
        let err = dispatch(&cx(&e, &s, d.path()), op, args).unwrap_err();
        assert_eq!(err.code, E_BAD_INPUT, "{op}: {err}");
    }
}

/// hpb15 (D-8QV9G, D-KQ4CA): the `publish` op takes the coordinator's strict request
/// `{tag, to, site, keep_latest?}`. An unknown key is the shared nearest-key refusal, a missing
/// field and a `keep_latest` that is not a boolean are the op's argument errors, and no profile
/// or audience can be passed. Each is refused before the user config or a hub is read.
#[test]
fn hpb15_the_publish_op_is_strict() {
    let (d, e) = project();
    let s = human();
    let c = cx(&e, &s, d.path());
    let err = dispatch(
        &c,
        "publish",
        json!({"tag": "v1.0.0", "to": "pub", "ste": "docs"}),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT);
    assert_eq!(err.message, "publish: unknown field \"ste\"");
    assert!(err.fix.starts_with("did you mean \"site\"?"), "{err}");
    for key in ["profile", "audience", "token", "ratify"] {
        let mut args = json!({"tag": "v1.0.0", "to": "pub", "site": "docs"});
        args[key] = json!("x");
        let err = dispatch(&c, "publish", args).unwrap_err();
        assert_eq!(err.code, E_BAD_INPUT, "{key}");
        assert_eq!(
            err.message,
            format!("publish: unknown field \"{key}\""),
            "{key}"
        );
    }
    for args in [
        json!({"to": "pub", "site": "docs"}),
        json!({"tag": "v1.0.0", "to": "pub", "site": "docs", "keep_latest": "true"}),
    ] {
        let err = dispatch(&c, "publish", args.clone()).unwrap_err();
        assert_eq!(err.code, E_BAD_INPUT, "{args}");
        assert!(err.message.starts_with("publish: "), "{args}: {err}");
        assert_eq!(
            err.fix, "args for publish: {tag, to, site, keep_latest?}",
            "{args}"
        );
    }
}

#[test]
fn ctl2_status_reports_views_owners_seq_open_report_and_quarantine() {
    let (d, e) = project();
    let s = human();
    doc(&e, "a");
    let v = dispatch(&cx(&e, &s, d.path()), "status", json!({})).unwrap();
    assert_eq!(v["landings"], 0);
    let work = &v["views"][0];
    assert_eq!(work["name"], "work");
    assert_eq!(work["changes"], 1);
    assert_eq!(work["owner"]["actor"], "human:t");
    assert_eq!(work["owner"]["run"], "cli");
    assert!(v["seq"]["offset"].as_u64().unwrap() > 0, "{v}");
    assert_eq!(v["open_report"]["index_rebuilt"], false);
    assert_eq!(v["quarantine"], json!([]));
    // a quarantine file appears in the listing
    std::fs::write(
        d.path().join(".rdy/store/segments/seg-000000.log.torn-123"),
        b"x",
    )
    .unwrap();
    std::fs::write(d.path().join(".rdy/store/index.redb.damaged-1"), b"x").unwrap();
    std::fs::write(d.path().join(".rdy/store/unrelated"), b"x").unwrap();
    assert_eq!(
        quarantine(d.path()),
        vec![
            "index.redb.damaged-1".to_string(),
            "segments/seg-000000.log.torn-123".to_string()
        ]
    );
    let v = dispatch(&cx(&e, &s, d.path()), "status", json!({})).unwrap();
    assert_eq!(v["quarantine"].as_array().unwrap().len(), 2);
    // a plain status never waits on the writer for a census
    assert!(v.get("log_bytes").is_none(), "{v}");
    // mh7: the byte report joins the keys above when asked for
    let v = dispatch(&cx(&e, &s, d.path()), "status", json!({"log_bytes": true})).unwrap();
    assert!(v["log_bytes"].as_u64().unwrap() > 0, "{v}");
    assert_eq!(v["removed_bytes"], 0);
    // the memory report is the daemon's: a run with no daemon leaves it out
    assert!(v.get("memory").is_none(), "{v}");
    let rows = v["by_kind"].as_array().unwrap();
    assert!(!rows.is_empty(), "{v}");
    assert_eq!(
        rows.iter()
            .map(|r| r["bytes"].as_u64().unwrap())
            .sum::<u64>(),
        v["log_bytes"].as_u64().unwrap()
    );
}

#[test]
fn ctl2_show_ls_impact_tags_log_read_canon_by_default_and_a_view_on_request() {
    let (d, e) = project();
    let s = human();
    let w = doc(&e, "a");
    let id = w["created"]["$d"].as_str().unwrap().to_string();
    let c = cx(&e, &s, d.path());
    let err = dispatch(&c, "show", json!({"id": id})).unwrap_err();
    assert!(
        err.code == rdy_engine::E_UNKNOWN_BLOCK || err.code == rdy_engine::E_NOT_FOUND,
        "canon has no such block yet: {err}"
    );
    let v = dispatch(&c, "show", json!({"id": id, "scope": "work"})).unwrap();
    assert_eq!(v["id"], id);
    let v = dispatch(&c, "ls", json!({"scope": "work"})).unwrap();
    assert_eq!(v[0]["name"], "a");
    let v = dispatch(&c, "ls", json!({})).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 0, "canon is empty");
    let v = dispatch(&c, "impact", json!({"id": id, "scope": "work"})).unwrap();
    assert!(
        v["items"].is_array(),
        "impact is {{items, by_area?}} like rdy_impact"
    );
    let v = dispatch(&c, "tags", json!({})).unwrap();
    assert_eq!(v["versions"], json!([]));
    let v = dispatch(&c, "log", json!({})).unwrap();
    assert_eq!(v, json!([]));
    let err = dispatch(&c, "ls", json!({"scope": "work", "bogus": 1})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT);
    assert!(err.message.starts_with("ls:"), "{err}");
}

#[test]
fn ctl2_block_returns_yaml_for_the_editor() {
    let (d, e) = project();
    let s = human();
    let w = doc(&e, "a");
    let id = w["created"]["$d"].as_str().unwrap().to_string();
    let v = dispatch(
        &cx(&e, &s, d.path()),
        "block",
        json!({"id": id, "view": "work"}),
    )
    .unwrap();
    assert_eq!(v["id"], id);
    assert!(v["yaml"].as_str().unwrap().contains("title: D"), "{v}");
    assert!(v["version"].as_str().unwrap().len() >= 12);
}

#[test]
fn ctl2_render_export_and_check_resolve_relative_paths_against_the_session_cwd() {
    let (d, e) = project();
    let s = human();
    doc(&e, "a");
    write_typed(&e, |r| {
        r.propose(&human(), "work", "p", Some("test summary"))
            .and_then(|p| {
                r.land_report(
                    &Session::human("human:t".into(), Role::Approver).unwrap(),
                    &p.id,
                )
            })
    })
    .unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let c = cx(&e, &s, cwd.path());
    let v = dispatch(&c, "export", json!({"out": "exp", "format": "md"})).unwrap();
    assert_eq!(v["docs"], 1);
    assert!(cwd.path().join("exp").is_dir(), "export went to cwd/exp");
    let v = dispatch(&c, "render", json!({"out": "site"})).unwrap();
    assert!(v["pages"].as_u64().unwrap() >= 1, "{v}");
    assert!(cwd.path().join("site").is_dir());
    // no op writes a format-3 tree (O12): the engine writes the one check lints
    e.read()
        .export(&Scope::Canon, &cwd.path().join("exp3"))
        .unwrap();
    let v = dispatch(&c, "check", json!({"path": "exp3"})).unwrap();
    assert!(
        v.as_array().unwrap().is_empty(),
        "a fresh export lints clean: {v}"
    );
    let abs = d.path().join("exp2");
    dispatch(
        &c,
        "export",
        json!({"out": abs.to_string_lossy(), "format": "md"}),
    )
    .unwrap();
    assert!(abs.is_dir(), "an absolute path is used as given");
}

#[test]
fn ctl2_an_rdy_error_becomes_an_error_reply_with_issues_and_corrected() {
    let mut e = RdyError::new(E_BAD_INPUT, "m", "f");
    e.issues.push(rdy_schema::Issue {
        severity: rdy_schema::Severity::Error,
        code: "X",
        block: None,
        message: "i".into(),
        fix: "fx".into(),
    });
    let e = e.with_corrected(json!({"a": 1}));
    let r: ErrorReply = e.into();
    assert_eq!(
        (r.code.as_str(), r.message.as_str(), r.fix.as_str()),
        ("E_BAD_INPUT", "m", "f")
    );
    assert_eq!(r.extra["issues"][0]["code"], "X");
    assert_eq!(r.extra["corrected"]["a"], 1);
    let r2: ErrorReply = RdyError::new(E_BAD_INPUT, "m", "f").into();
    assert!(!r2.extra.contains_key("issues"));
}

#[test]
fn ctl2_the_session_op_is_answered_by_the_host_not_by_dispatch() {
    let (d, e) = project();
    let s = human();
    let err = dispatch(&cx(&e, &s, d.path()), "session", json!({})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT);
    assert_eq!(
        err.message,
        "the session op is answered by the daemon connection, not by dispatch"
    );
}

#[test]
fn ctl2_new_propose_approve_tag_land_through_the_writer_and_the_next_read_sees_them() {
    let (d, e) = project();
    let s = human();
    let c = cx(&e, &s, d.path());
    let v = dispatch(&c, "new_folder", json!({"path": "wallets"})).unwrap();
    assert!(v["change"].is_string(), "{v}");
    let v = dispatch(&c, "new_doc", json!({"path": "wallets/tx", "title": "Tx"})).unwrap();
    assert!(
        v["created"]
            .as_object()
            .unwrap()
            .values()
            .any(|x| x.as_str().unwrap().starts_with("d-"))
    );
    let p = dispatch(
        &c,
        "propose",
        json!({"title": "first", "summary": "test summary"}),
    )
    .unwrap();
    let pid = p["id"].as_str().unwrap().to_string();
    let l = dispatch(&c, "approve", json!({"proposal": pid})).unwrap();
    assert!(l["landing"].is_string(), "{l}");
    let t = dispatch(&c, "tag", json!({"version": "v0.1.0"})).unwrap();
    assert_eq!(t["name"], "v0.1.0");
    let st = dispatch(&c, "status", json!({})).unwrap();
    assert_eq!(st["landings"], 1);
    assert!(
        st["version_position"]["label"]
            .as_str()
            .unwrap()
            .contains("v0.1.0"),
        "{st}"
    );
    let log = dispatch(&c, "log", json!({})).unwrap();
    assert_eq!(log[0]["title"], "first");
    assert_eq!(log[0]["tags"], json!(["v0.1.0"]));
}

#[test]
fn ctl2_an_agent_may_write_but_not_approve_alone_tag_or_import() {
    let (d, e) = project();
    let a = Session::agent("agent:w".into(), Some("r1".into()), Role::Writer).unwrap();
    let c = cx(&e, &a, d.path());
    let v = dispatch(&c, "new_doc", json!({"path": "a"})).unwrap();
    assert!(v["change"].is_string());
    assert_eq!(
        dispatch(&c, "status", json!({})).unwrap()["views"][0]["name"],
        "r1",
        "the agent's default view is its run"
    );
    let p = dispatch(&c, "propose", json!({"title": "t"})).unwrap();
    let err = dispatch(&c, "approve", json!({"proposal": p["id"]})).unwrap_err();
    assert_eq!(err.code, rdy_engine::E_PERMISSION);
    assert_eq!(
        err.message,
        "an agent approves only by relaying a person's approval"
    );
    let err = dispatch(&c, "tag", json!({"version": "v0.1.0"})).unwrap_err();
    assert_eq!(err.code, rdy_engine::E_PERMISSION);
    assert_eq!(err.message, "agent sessions cannot tag");
    assert_eq!(
        err.fix,
        "tags are the person's acts: ask the person to run the command"
    );
    // an agent writer may import (D-Y9DNZ): a missing tree is the file's error, not a refusal
    let err = dispatch(&c, "import", json!({"dir": "x", "view": "r1"})).unwrap_err();
    assert_eq!(err.code, rdy_engine::E_BAD_INPUT, "{err:?}");
    assert!(err.message.contains("rdy-export.yaml"), "{err:?}");
}

#[test]
fn ctl2_edit_block_round_trips_through_yaml() {
    let (d, e) = project();
    let s = human();
    let c = cx(&e, &s, d.path());
    let w = dispatch(&c, "new_doc", json!({"path": "a", "title": "Before"})).unwrap();
    let id = w["created"]
        .as_object()
        .unwrap()
        .values()
        .find(|x| x.as_str().unwrap().starts_with("d-"))
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let b = dispatch(&c, "block", json!({"id": id})).unwrap();
    let yaml = b["yaml"]
        .as_str()
        .unwrap()
        .replace("title: Before", "title: After");
    let v = dispatch(&c, "edit_block", json!({"yaml": yaml})).unwrap();
    assert!(v["change"].is_string(), "{v}");
    let shown = dispatch(&c, "show", json!({"id": id, "scope": "work"})).unwrap();
    assert_eq!(shown["fields"]["title"], "After");
    let err = dispatch(&c, "edit_block", json!({"yaml": "not: [valid"})).unwrap_err();
    assert_eq!(err.code, rdy_engine::E_BAD_INPUT);
}

#[test]
fn ctl2_import_reindex_and_fsck_run_and_fsck_reports_the_open() {
    let (d, e) = project();
    let s = human();
    let c = cx(&e, &s, d.path());
    dispatch(&c, "new_doc", json!({"path": "a"})).unwrap();
    let p = dispatch(
        &c,
        "propose",
        json!({"title": "t", "summary": "test summary"}),
    )
    .unwrap();
    dispatch(&c, "approve", json!({"proposal": p["id"]})).unwrap();
    let other = tempfile::tempdir().unwrap();
    let o = Local::new(Rdy::init(other.path(), "rdy-standard").unwrap());
    let dir = other.path().join("exp");
    {
        let oc = cx(&o, &s, other.path());
        dispatch(&oc, "new_doc", json!({"path": "b"})).unwrap();
        o.read().export(&Scope::View("work".into()), &dir).unwrap();
    }
    o.close().unwrap();
    let v = dispatch(
        &c,
        "import",
        json!({"dir": dir.to_string_lossy(), "view": "imp"}),
    )
    .unwrap();
    assert!(!v["created"].as_object().unwrap().is_empty(), "{v}");
    assert_eq!(
        dispatch(&c, "reindex", json!({})).unwrap(),
        json!({"reindexed": true})
    );
    let f = dispatch(&c, "fsck", json!({})).unwrap();
    assert_eq!(f["landings"], 1);
    assert!(f["frames"].as_u64().unwrap() > 0);
    assert_eq!(f["open_report"]["index_rebuilt"], false);
    assert_eq!(f["quarantine"], json!([]));
    // mh7: the byte report joins the result
    assert!(f["log_bytes"].as_u64().unwrap() > 0, "{f}");
    assert_eq!(f["removed_bytes"], 0);
    assert!(
        f["by_kind"].as_array().is_some_and(|r| !r.is_empty()),
        "{f}"
    );
    assert_eq!(
        dispatch(&c, "status", json!({})).unwrap()["landings"],
        1,
        "the state was republished after reindex"
    );
}

#[test]
fn ctl2_a_refused_approve_is_the_gates_error_and_writes_nothing() {
    let (d, e) = project();
    let s = human();
    let c = cx(&e, &s, d.path());
    let err = dispatch(&c, "approve", json!({"proposal": "p-nothing"})).unwrap_err();
    assert_ne!(err.code, rdy_engine::E_INTERNAL);
    assert_eq!(dispatch(&c, "status", json!({})).unwrap()["landings"], 0);
}

#[test]
fn cbrf1_edit_block_bounds_max_tokens_like_the_brief_op() {
    let (d, e) = project();
    let s = human();
    let c = cx(&e, &s, d.path());
    let w = dispatch(&c, "new_doc", json!({"path": "a", "title": "Before"})).unwrap();
    let id = w["created"]
        .as_object()
        .unwrap()
        .values()
        .find(|x| x.as_str().unwrap().starts_with("d-"))
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let over = dispatch(&c, "brief", json!({"ids": [id], "max_tokens": 100_001})).unwrap_err();
    assert_eq!(over.code, "E_LIMIT");
    let yaml = dispatch(&c, "block", json!({"id": id})).unwrap()["yaml"]
        .as_str()
        .unwrap()
        .replace("title: Before", "title: After");
    let err = dispatch(
        &c,
        "edit_block",
        json!({"yaml": yaml, "max_tokens": 100_001}),
    )
    .unwrap_err();
    assert_eq!(err.code, "E_LIMIT", "{err:?}");
    assert_eq!(err.message, over.message);
    let shown = dispatch(&c, "show", json!({"id": id, "scope": "work"})).unwrap();
    assert_eq!(shown["fields"]["title"], "Before", "nothing was written");
    let ok = dispatch(
        &c,
        "edit_block",
        json!({"yaml": yaml, "max_tokens": 100_000}),
    )
    .unwrap();
    assert!(ok["change"].is_string(), "{ok}");
}

/// rdb7 (D-6H0ZX): `fsck --clean-quarantine` overwrites a damaged index with zeros and syncs it
/// before it deletes it; a torn segment tail is removed as before.
#[test]
fn rdb7_clean_quarantine_zeroes_damaged_indexes() {
    let d = tempfile::tempdir().unwrap();
    let store = d.path().join(".rdy/store");
    std::fs::create_dir_all(store.join("segments")).unwrap();
    std::fs::write(store.join("segments/seg-00000001.log.torn-7"), b"torn").unwrap();
    let damaged = store.join("index.redb.damaged-3");
    let old = b"old index canary drawing ".repeat(100_000);
    std::fs::write(&damaged, &old).unwrap();
    let (c, zeroed) = rdy_store::fsutil::record_zeroed(|| clean_quarantine(d.path()));
    assert_eq!(
        c.removed,
        vec![
            "index.redb.damaged-3".to_string(),
            "segments/seg-00000001.log.torn-7".to_string()
        ]
    );
    assert!(c.skipped.is_empty(), "{:?}", c.skipped);
    assert_eq!(zeroed.len(), 1, "{zeroed:?}");
    assert_eq!(zeroed[0].path, damaged);
    assert_eq!(zeroed[0].len, old.len() as u64);
    assert!(zeroed[0].all_zero, "every byte is zero before the delete");
    assert!(!damaged.exists());
}

/// A torn span-map tail that a writable open moved aside is listed with the other quarantine
/// files, and the human's clean removes it with a plain delete (the journal holds no payload
/// text, so it is not zeroed first).
#[test]
fn r5902_torn_span_map_tail_is_listed_and_cleaned() {
    let d = tempfile::tempdir().unwrap();
    let store = d.path().join(".rdy/store");
    std::fs::create_dir_all(store.join("segments")).unwrap();
    std::fs::write(store.join("SPANMAP.torn-40"), b"torn").unwrap();
    std::fs::write(store.join("SPANMAP"), b"kept").unwrap();
    assert_eq!(quarantine(d.path()), vec!["SPANMAP.torn-40".to_string()]);
    let (c, zeroed) = rdy_store::fsutil::record_zeroed(|| clean_quarantine(d.path()));
    assert_eq!(c.removed, vec!["SPANMAP.torn-40".to_string()]);
    assert!(c.skipped.is_empty(), "{:?}", c.skipped);
    assert!(zeroed.is_empty(), "{zeroed:?}");
    assert!(!store.join("SPANMAP.torn-40").exists());
    assert!(
        store.join("SPANMAP").exists(),
        "the map itself is no quarantine file"
    );
}

/// rdb7 (ruling task-7 Round 2, F6): a damaged index with a second link is not zeroed, since the
/// zeroing is for rdy's own index file only: it is skipped untouched, the store logs it, and the
/// other link keeps its bytes.
#[test]
fn rdb7_clean_quarantine_skips_a_damaged_index_with_two_links() {
    let d = tempfile::tempdir().unwrap();
    let store = d.path().join(".rdy/store");
    std::fs::create_dir_all(store.join("segments")).unwrap();
    let damaged = store.join("index.redb.damaged-3");
    let old = b"old index canary drawing ".repeat(1000);
    std::fs::write(&damaged, &old).unwrap();
    let other = d.path().join("other-link");
    std::fs::hard_link(&damaged, &other).unwrap();
    let capture = rdy_store::capture_notices_for_tests(&[&damaged.display().to_string()]);
    let (c, zeroed) = rdy_store::fsutil::record_zeroed(|| clean_quarantine(d.path()));
    let lines = capture.notices();
    drop(capture);
    assert!(c.removed.is_empty(), "{:?}", c.removed);
    assert_eq!(c.skipped.len(), 1, "{:?}", c.skipped);
    assert_eq!(c.skipped[0].0, "index.redb.damaged-3");
    assert!(
        c.skipped[0].1.contains("more than one link"),
        "{:?}",
        c.skipped
    );
    assert_eq!(zeroed, vec![]);
    assert_eq!(std::fs::read(&damaged).unwrap(), old, "skipped untouched");
    assert_eq!(std::fs::read(&other).unwrap(), old);
    assert_eq!(lines.len(), 1, "{lines:?}");
}

#[test]
fn qclean1_clean_quarantine_removes_regular_quarantine_files_and_nothing_else() {
    let d = tempfile::tempdir().unwrap();
    let store = d.path().join(".rdy/store");
    std::fs::create_dir_all(store.join("segments")).unwrap();
    std::fs::write(store.join("segments/seg-00000001.log"), b"live segment").unwrap();
    std::fs::write(store.join("segments/seg-00000001.log.torn-77"), b"torn").unwrap();
    std::fs::write(store.join("index.redb"), b"live index").unwrap();
    std::fs::write(store.join("index.redb.damaged-1"), b"old index").unwrap();
    let outside = d.path().join("keep.txt");
    std::fs::write(&outside, b"keep").unwrap();
    rdy_store::pio::symlink(&outside, store.join("segments/link.torn-5")).unwrap();
    std::fs::create_dir(store.join("index.redb.damaged-dir")).unwrap();
    std::fs::write(store.join("index.redb.damaged-dir/inner"), b"x").unwrap();
    let c = clean_quarantine(d.path());
    assert_eq!(
        c.removed,
        vec![
            "index.redb.damaged-1".to_string(),
            "segments/seg-00000001.log.torn-77".to_string()
        ]
    );
    assert_eq!(
        c.skipped,
        vec![
            (
                "index.redb.damaged-dir".to_string(),
                "not a regular file".to_string()
            ),
            (
                "segments/link.torn-5".to_string(),
                "not a regular file".to_string()
            ),
        ]
    );
    assert!(outside.exists(), "a symlink's target is never touched");
    assert!(
        store.join("index.redb.damaged-dir/inner").exists(),
        "a directory is never recursed"
    );
    assert!(store.join("segments/seg-00000001.log").exists() && store.join("index.redb").exists());
    assert_eq!(
        quarantine(d.path()),
        vec![
            "index.redb.damaged-dir".to_string(),
            "segments/link.torn-5".to_string()
        ]
    );
    assert_eq!(
        clean_quarantine(tempfile::tempdir().unwrap().path()),
        Default::default(),
        "no store, nothing to do"
    );
}

#[test]
fn wccm1_wc_nonce_waits_for_a_commit_still_in_flight() {
    // a client sends wc_commit and dies; the next command's wc_nonce must not answer "not
    // found" while that write is queued behind another, or the journal is dropped and the stage
    // is committed a second time
    let d = tempfile::tempdir().unwrap();
    let shared = rdy_daemon::Shared::new(Rdy::init(d.path(), "rdy-standard").unwrap());
    let e = shared.engine();
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocker = {
        let e = std::sync::Arc::clone(&e);
        std::thread::spawn(move || {
            e.write(Box::new(move |_r| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(Value::Null)
            }))
            .unwrap();
        })
    };
    started_rx.recv().unwrap();
    let nonce = "wccm1-in-flight-nonce";
    let commit = {
        let (e, root) = (std::sync::Arc::clone(&e), d.path().to_path_buf());
        std::thread::spawn(move || {
            let s = human();
            let c = OpContext {
                engine: &*e,
                session: &s,
                human: "human:t",
                cwd: &root,
                agent: &rdy_engine::signing_crypto::UnavailableAgent,
            };
            dispatch(
                &c,
                "wc_commit",
                json!({
                    "view": "work",
                    "ops": [{"op": "create", "type": "doc", "id": "$d", "fields": {"name": "a", "title": "A", "doc_type": "page"}}],
                    "nonce": nonce,
                    "rewrite": [],
                    "message": "in flight",
                }),
            )
            .unwrap()
        })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !rdy_daemon::wc_in_flight(nonce) {
        assert!(
            std::time::Instant::now() < deadline,
            "wc_commit never started"
        );
        std::thread::yield_now();
    }
    let lookup = {
        let (e, root) = (std::sync::Arc::clone(&e), d.path().to_path_buf());
        std::thread::spawn(move || {
            let s = human();
            let c = OpContext {
                engine: &*e,
                session: &s,
                human: "human:t",
                cwd: &root,
                agent: &rdy_engine::signing_crypto::UnavailableAgent,
            };
            dispatch(
                &c,
                "wc_nonce",
                json!({"view": "work", "nonce": nonce, "rewrite": []}),
            )
            .unwrap()
        })
    };
    // the lookup gets the time it needs to answer early; it must still be waiting
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while !lookup.is_finished() && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    release_tx.send(()).unwrap();
    blocker.join().unwrap();
    let committed = commit.join().unwrap();
    let found = lookup.join().unwrap();
    assert!(committed["change"].is_string(), "{committed}");
    assert_eq!(found["change"], committed["change"], "{found}");
    assert!(!rdy_daemon::wc_in_flight(nonce));
    shared.shutdown().unwrap();
}

#[test]
fn wcfg1_wc_put_blob_stores_a_file_and_refuses_a_reader_a_directory_and_a_missing_file() {
    let (d, e) = project();
    std::fs::write(d.path().join("chart.png"), b"\x89PNG chart").unwrap();
    let s = human();
    let v = dispatch(
        &cx(&e, &s, d.path()),
        "wc_put_blob",
        json!({"path": "chart.png"}),
    )
    .unwrap();
    assert_eq!(v["bytes"], 10, "{v}");
    let hash = v["hash"].as_str().unwrap().to_string();
    assert_eq!(hash.len(), 64, "{v}");
    let again = dispatch(
        &cx(&e, &s, d.path()),
        "wc_put_blob",
        json!({"path": "chart.png"}),
    )
    .unwrap();
    assert_eq!(again["hash"], hash.as_str(), "content addressed");
    let reader = Session::human("human:r".into(), Role::Reader).unwrap();
    let err = dispatch(
        &cx(&e, &reader, d.path()),
        "wc_put_blob",
        json!({"path": "chart.png"}),
    )
    .unwrap_err();
    assert_eq!(err.code, rdy_engine::E_PERMISSION);
    let err = dispatch(&cx(&e, &s, d.path()), "wc_put_blob", json!({"path": "."})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    let err = dispatch(
        &cx(&e, &s, d.path()),
        "wc_put_blob",
        json!({"path": "none.png"}),
    )
    .unwrap_err();
    assert_eq!(err.code, rdy_engine::E_IO, "{err}");
    let err = dispatch(
        &cx(&e, &s, d.path()),
        "wc_put_blob",
        json!({"path": "chart.png", "x": 1}),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
}

#[test]
fn msw11_a_wc_nonce_since_the_seen_head_finds_the_commit_behind_many_others() {
    use rdy_engine::engine::Engine as _;
    let (d, e) = project();
    let s = human();
    let c = cx(&e, &s, d.path());
    let commit = |name: String, nonce: String| {
        let v = dispatch(
            &c,
            "wc_commit",
            json!({
                "view": "work",
                "ops": [{"op": "create", "type": "doc", "id": "$d", "fields": {"name": name, "title": "D", "doc_type": "page"}}],
                "nonce": nonce,
                "rewrite": [],
                "message": "m",
            }),
        )
        .unwrap();
        assert!(v["change"].is_string(), "{v}");
    };
    commit("first".into(), "first".into());
    let since = e.read().view_head("work").unwrap().head.to_string();
    commit("mine".into(), "mine".into());
    for i in 0..20 {
        commit(format!("d{i}"), format!("other-{i}"));
    }
    let probe = dispatch(
        &c,
        "wc_nonce",
        json!({"view": "work", "nonce": "mine", "rewrite": [], "since": since}),
    )
    .unwrap();
    assert!(probe["change"].is_string(), "{probe}");
    let none = dispatch(
        &c,
        "wc_nonce",
        json!({"view": "work", "nonce": "none", "rewrite": [], "since": since}),
    )
    .unwrap();
    assert!(none["change"].is_null(), "{none}");
}

#[test]
fn hd3_wc_commit_refuses_an_op_with_an_unknown_field() {
    use rdy_engine::engine::Engine as _;
    let (d, e) = project();
    let s = human();
    let err = dispatch(
        &cx(&e, &s, d.path()),
        "wc_commit",
        json!({
            "view": "work", "nonce": "n1", "rewrite": [], "message": "m",
            "ops": [{"op": "create", "type": "doc", "id": "$d", "prent": "x",
                     "fields": {"name": "a", "title": "D", "doc_type": "page"}}]
        }),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert_eq!(err.message, "op 0: unknown field \"prent\"");
    assert!(
        err.fix
            .starts_with("did you mean \"parent\"? the fields are "),
        "{err}"
    );
    assert!(e.read().view_head("work").is_none(), "nothing written");
}

#[test]
fn hd3_an_op_arg_typo_gets_a_did_you_mean() {
    let (d, e) = project();
    let s = human();
    let err = dispatch(&cx(&e, &s, d.path()), "tags", json!({"verbos": true})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert_eq!(err.message, "tags: unknown field \"verbos\"");
    assert_eq!(err.fix, "remove \"verbos\"; it takes no fields");
    let err = dispatch(&cx(&e, &s, d.path()), "log", json!({"limt": 5})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert_eq!(err.message, "log: unknown field \"limt\"");
    assert_eq!(
        err.fix,
        "did you mean \"limit\"? the fields are limit, since, verify"
    );
}

/// hc8: the dump op's shape hint names `after`, the field `DumpArgs` now takes.
#[test]
fn hc8_a_malformed_dump_arg_gets_a_shape_hint_that_names_after() {
    let (d, e) = project();
    let s = human();
    let err = dispatch(&cx(&e, &s, d.path()), "dump", json!({"out": 5})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert_eq!(err.fix, "args for dump: {out, after?}", "{err}");
}

#[test]
fn hd3_an_alt_member_with_an_unknown_field_is_refused() {
    let (d, e) = project();
    let s = human();
    let err = dispatch(
        &cx(&e, &s, d.path()),
        "alt",
        json!({"op": "create", "title": "t", "members": [
            {"label": "a", "view": "v", "viw": 1},
            {"label": "b", "view": "w"}
        ]}),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert_eq!(err.message, "alt: unknown field \"members[0].viw\"");
    assert_eq!(err.fix, "did you mean \"view\"? the fields are label, view");
}

/// A tension detector that always fails: every tension read of the state errs.
struct Failing;
static FAILING_DETS: [&dyn rdy_engine::tensions::Detector; 1] = [&Failing];
impl rdy_engine::tensions::Detector for Failing {
    fn kind(&self) -> rdy_engine::tensions::TensionKind {
        rdy_engine::tensions::TensionKind::EditCollision
    }
    fn detect(
        &self,
        _cx: &rdy_engine::tensions::DetectCx<'_>,
        _seeds: Option<&std::collections::BTreeSet<rdy_model::BlockId>>,
        _out: &mut Vec<rdy_engine::tensions::Found>,
    ) -> Result<(), RdyError> {
        Err(RdyError::new(
            rdy_engine::E_INTERNAL,
            "boom",
            "a test detector",
        ))
    }
}

/// cc15: a coverage read error never fails `status`: the coverage is left out and
/// `coverage_error` says why.
#[test]
fn cc15_a_coverage_read_error_never_fails_status() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    r.set_detectors_for_tests(&FAILING_DETS);
    let e = Local::new(r);
    let s = human();
    let v = dispatch(&cx(&e, &s, dir.path()), "status", json!({})).unwrap();
    assert!(v.get("coverage").is_none(), "{v:#}");
    assert!(
        v["coverage_error"]
            .as_str()
            .is_some_and(|m| m.starts_with("E_INTERNAL: ") && m.contains("boom")),
        "{v:#}"
    );
    assert_eq!(v["landings"], 0, "the rest of the status stands");
}

/// cc15 (perf fix): `status` reads the memoised coverage summary and never builds the full
/// report (every issue cloned, given a path and sorted); its numbers are the report's.
/// Fix round 2 (FW-PF2; `daemon_read_during_big_write`): a write to a view leaves canon as it
/// was, so the next status carries canon's coverage from the state before and builds no state
/// layer; its numbers still agree with the report.
#[test]
fn cc15_status_after_a_view_write_carries_canons_coverage() {
    let (d, e) = project();
    let s = human();
    doc(&e, "a");
    let c = cx(&e, &s, d.path());
    dispatch(&c, "status", json!({})).unwrap();
    let before = rdy_engine::coverage::state_layer_builds();
    doc(&e, "b");
    let v = dispatch(&c, "status", json!({})).unwrap();
    assert_eq!(
        rdy_engine::coverage::state_layer_builds(),
        before,
        "carried, not built in full: {v:#}"
    );
    let report = dispatch(&c, "coverage", json!({})).unwrap();
    for k in ["score", "dimensions", "issues_total", "kinds"] {
        assert_eq!(v["coverage"][k], report[k], "{k}: {v:#} vs {report:#}");
    }
}

#[test]
fn cc15_status_builds_no_coverage_report_and_agrees_with_it() {
    let (d, e) = project();
    let s = human();
    doc(&e, "a");
    let c = cx(&e, &s, d.path());
    let before = rdy_engine::coverage::report_builds();
    let v = dispatch(&c, "status", json!({})).unwrap();
    assert_eq!(rdy_engine::coverage::report_builds(), before, "{v:#}");
    assert!(v.get("coverage_error").is_none(), "{v:#}");
    let report = dispatch(&c, "coverage", json!({})).unwrap();
    for k in [
        "score",
        "dimensions",
        "issues_total",
        "kinds",
        "similar_kinds",
    ] {
        assert_eq!(v["coverage"][k], report[k], "{k}: {v:#} vs {report:#}");
    }
}

#[test]
fn di12_pending_and_answer_refuse_a_field_they_do_not_take() {
    // FW-HD1: every mutation request refuses unknown fields, and so do the queue's ops
    let (d, e) = project();
    let s = human();
    let c = cx(&e, &s, d.path());
    let q = dispatch(&c, "pending", json!({})).unwrap();
    assert_eq!(q["items"], json!([]), "{q}");
    assert_eq!(q["snoozed"], 0, "{q}");
    for (op, args) in [
        ("pending", json!({"max_tokens": 100, "limit": 3})),
        (
            "answer",
            json!({"ref": "P-x@1", "option": "approve", "force": true}),
        ),
        (
            "answer",
            json!({"all_recommended": [{"ref": "P-x@1", "hash": "00"}]}),
        ),
    ] {
        let err = dispatch(&c, op, args).unwrap_err();
        assert_eq!(err.code, E_BAD_INPUT, "{op}: {err}");
    }
    // a malformed item ref is bad input too, not a missing item
    let err = dispatch(&c, "answer", json!({"ref": "nope", "option": "approve"})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    // a request must name its item, or the items to answer with their recommendation
    let err = dispatch(&c, "answer", json!({"option": "approve"})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    let err = dispatch(
        &c,
        "answer",
        json!({"ref": "P-x@1", "option": "approve", "all_recommended": [{"ref": "P-x@1"}]}),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
}

/// A project whose view `work` holds a prose block with secret text; returns its id.
fn secret_project() -> (tempfile::TempDir, Local, String) {
    let (d, e) = project();
    let w = write_typed(&e, move |r| {
        let ops = serde_json::from_value(json!([
            {"op": "create", "type": "folder", "id": "$f", "fields": {"name": "design", "title": "Design"}},
            {"op": "create", "type": "doc", "id": "$d", "parent": "$f", "fields": {"title": "Doc", "doc_type": "page"}},
            {"op": "create", "type": "prose", "id": "$p", "parent": "$d", "body": "The launch code is ZEBRA-7731."}
        ]))
        .unwrap();
        r.write(&human(), WriteRequest { view: "work".into(), ops, justification: None, message: String::new() })
    })
    .unwrap();
    let id = w["created"]["$p"].as_str().unwrap().to_string();
    (d, e, id)
}

fn keys(v: &Value) -> std::collections::BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

#[test]
fn rdx5_daemon_redact_reports_and_records() {
    let _clock = rdy_engine::pin_clock(1_000_000);
    let (d, e, id) = secret_project();
    let s = human();
    let c = cx(&e, &s, d.path());
    // a dry run: the result, the shared text and nothing written
    let end = e.read().seq();
    let v = dispatch(
        &c,
        "redact",
        json!({"targets": [id], "reason_class": "secret", "reason": " leaked ", "dry_run": true}),
    )
    .unwrap();
    assert_eq!(
        keys(&v),
        [
            "change",
            "dry_run",
            "reason",
            "reason_class",
            "redaction",
            "report",
            "text",
            "warnings"
        ]
        .into_iter()
        .map(String::from)
        .collect()
    );
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["reason"], "leaked");
    assert_eq!(v["reason_class"], "secret");
    assert!(v["change"].is_null() && v["redaction"].is_null());
    assert_eq!(v["report"]["targets"], json!([{"all_versions": id}]));
    // M3a Task 8 carries the redaction support, so the dry run's report says carried
    assert_eq!(v["report"]["assessment"], "carried");
    assert_eq!(v["warnings"].as_array().unwrap().len(), 5);
    let result: rdy_engine::redaction::RedactResult = serde_json::from_value(json!({
        "dry_run": v["dry_run"], "reason_class": v["reason_class"], "reason": v["reason"],
        "change": v["change"], "redaction": v["redaction"], "report": v["report"],
        "warnings": v["warnings"],
    }))
    .unwrap();
    let text = rdy_engine::redaction::report_text(&result, 4000)
        .unwrap()
        .text;
    assert_eq!(v["text"], text);
    assert!(text.starts_with("Redaction dry run\n"));
    assert!(text.ends_with("\nNo request was recorded."));
    assert_eq!(e.read().seq(), end, "a dry run writes nothing");
    // the defaults: not a dry run, the session's view, 4000 tokens
    let v = dispatch(
        &c,
        "redact",
        json!({"targets": [id], "reason_class": "personal", "reason": "a name"}),
    )
    .unwrap();
    assert_eq!(v["dry_run"], false);
    let change = v["change"].as_str().unwrap().to_string();
    let redaction = v["redaction"].as_str().unwrap().to_string();
    assert_eq!(change.len(), 64);
    assert!(v.get("truncated").is_none());
    assert!(v["consequences"].is_array(), "the mutation envelope: {v}");
    let text = v["text"].as_str().unwrap();
    assert!(text.starts_with("Redaction request\n"), "{text}");
    assert!(text.ends_with(&format!(
        "Recorded redaction {redaction} in change {change}.\n\nPropose the view to ask for approval."
    )));
    assert!(!text.contains("W_REDACTION_SECRET"));
    let st = e.read();
    let ch: rdy_model::Hash = change.parse().unwrap();
    assert!(st.included("work").contains(&ch), "the carrier is in work");
    let req = st
        .reader()
        .redaction_request(&redaction.parse().unwrap())
        .unwrap();
    assert_eq!(req.reason, "a name");
    assert_eq!(req.carrier, ch);
    drop(st);
    // an explicit view, by either spelling, and a budget
    let v = dispatch(
        &c,
        "redact",
        json!({"targets": [id], "reason_class": "legal", "reason": "a court order", "view": "view:work", "max_tokens": 20000}),
    )
    .unwrap();
    let ch2: rdy_model::Hash = v["change"].as_str().unwrap().parse().unwrap();
    assert!(e.read().included("work").contains(&ch2));
    // a small budget truncates the rows, never the warnings; a smaller one is refused first
    let full = dispatch(
        &c,
        "redact",
        json!({"targets": [id], "reason_class": "legal", "reason": "x", "dry_run": true, "max_tokens": 20000}),
    )
    .unwrap();
    // final review fix round 1, finding 6: one token short of the full text, the shortened
    // text must fit (its one row-list line replaces six outside rows and the inside rows, far
    // more than four bytes), so the reply is a truncated success, never a refusal
    let full_text = full["text"].as_str().unwrap();
    assert!(full.get("truncated").is_none(), "{full}");
    let need = full_text.len() / 4;
    assert!(
        need > 256,
        "the full text is over the smallest budget: {need}"
    );
    let rows = full["report"]["inside"].as_array().unwrap().len()
        + full["report"]["outside"].as_array().unwrap().len();
    assert!(rows >= 7, "the report has rows to omit: {full}");
    let v = dispatch(
        &c,
        "redact",
        json!({"targets": [id], "reason_class": "legal", "reason": "x", "dry_run": true, "max_tokens": need - 1}),
    )
    .unwrap();
    assert_eq!(v["truncated"], true, "{v}");
    let short = v["text"].as_str().unwrap();
    assert!(short.len() / 4 < need);
    assert!(
        short.contains("\nThe row list was omitted. Increase max_tokens to read it.\n"),
        "{short}"
    );
    assert!(
        !short.contains("location unknown."),
        "the rows are omitted: {short}"
    );
    let warnings = full["warnings"].as_array().unwrap();
    assert!(!warnings.is_empty());
    for w in warnings {
        let line = format!(
            "{}: {}",
            w["code"].as_str().unwrap(),
            w["message"].as_str().unwrap()
        );
        assert!(short.contains(&line), "every warning stays: {line}");
    }
    assert_eq!(
        v["report"], full["report"],
        "the structured report is complete"
    );
    assert!(short.ends_with("\nNo request was recorded."), "{short}");
    // a budget the lines that never truncate exceed (a 4096-byte reason at 256 tokens) is
    // refused, and writes nothing
    let end = e.read().seq();
    let err = dispatch(
        &c,
        "redact",
        json!({"targets": [id], "reason_class": "legal", "reason": "r".repeat(4096), "dry_run": true, "max_tokens": 256}),
    )
    .unwrap_err();
    assert_eq!(err.code, rdy_engine::E_REDACTION_BUDGET, "{err}");
    assert_eq!(e.read().seq(), end);
    let end = e.read().seq();
    for bad in [255, 20_001] {
        let err = dispatch(
            &c,
            "redact",
            json!({"targets": [id], "reason_class": "legal", "reason": "x", "max_tokens": bad}),
        )
        .unwrap_err();
        assert_eq!(err.code, E_BAD_INPUT);
        assert_eq!(err.message, "max_tokens must be from 256 to 20000.");
    }
    assert_eq!(e.read().seq(), end, "a refused budget writes nothing");
}

#[test]
fn rdx5_daemon_redact_preserves_roles_and_errors() {
    let _clock = rdy_engine::pin_clock(1_000_000);
    let (d, e, id) = secret_project();
    let args = |dry: bool| json!({"targets": [id], "reason_class": "secret", "reason": "leak", "dry_run": dry});
    let end = e.read().seq();
    // a reader may run the dry run, never record
    let reader = Session::human("human:t".into(), Role::Reader).unwrap();
    let c = cx(&e, &reader, d.path());
    dispatch(&c, "redact", args(true)).unwrap();
    let err = dispatch(&c, "redact", args(false)).unwrap_err();
    assert_eq!(err.code, "E_PERMISSION", "{err}");
    // an agent records under the existing ownership rules: never in the human's work view
    let a = Session::agent("agent:a".into(), Some("r1".into()), Role::Writer).unwrap();
    let c = cx(&e, &a, d.path());
    dispatch(&c, "redact", args(true)).unwrap();
    let mut w = args(false);
    w["view"] = json!("work");
    let err = dispatch(&c, "redact", w).unwrap_err();
    assert_eq!(err.code, "E_VIEW_OWNER", "{err}");
    assert_eq!(e.read().seq(), end, "refusals write nothing");
    // an agent's first request creates its own view and claims it, as its first commit would
    assert!(e.read().view_head("r1").is_none(), "r1 has no head yet");
    let v = dispatch(&c, "redact", args(false)).unwrap();
    let ch: rdy_model::Hash = v["change"].as_str().unwrap().parse().unwrap();
    assert!(e.read().included("r1").contains(&ch));
    let owner = e.read().view_head("r1").unwrap().owner.clone().unwrap();
    assert_eq!(
        (owner.actor.as_str(), owner.run.as_deref()),
        ("agent:a", Some("r1"))
    );
    // another agent may not record in it: the existing ownership error, unchanged
    let other = Session::agent("agent:b".into(), Some("r2".into()), Role::Writer).unwrap();
    let mut w = args(false);
    w["view"] = json!("r1");
    let err = dispatch(&cx(&e, &other, d.path()), "redact", w).unwrap_err();
    assert_eq!(err.code, "E_VIEW_OWNER", "{err}");
    assert_eq!(err.message, "view \"r1\" is owned by agent:a (run r1)");
    // the strict args: a near key names the field, in the args' order
    let s = human();
    let c = cx(&e, &s, d.path());
    let err = dispatch(
        &c,
        "redact",
        json!({"targets": [id], "reason_class": "secret", "reason": "x", "dryrun": true}),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert_eq!(err.message, "redact: unknown field \"dryrun\"");
    assert_eq!(
        err.fix,
        "did you mean \"dry_run\"? the fields are targets, reason_class, reason, dry_run, view, max_tokens"
    );
    let err = dispatch(&c, "redact", json!({"targets": [id]})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert!(err.message.starts_with("redact:"), "{err}");
    // the engine's own refusals pass through unchanged
    let err = dispatch(
        &c,
        "redact",
        json!({"targets": ["p-ZZZZZ"], "reason_class": "secret", "reason": "x"}),
    )
    .unwrap_err();
    assert_eq!(err.code, "E_REDACTION_TARGET");
    assert_eq!(err.message, "Cannot redact p-ZZZZZ: unknown target.");
    let err = dispatch(
        &c,
        "redact",
        json!({"targets": [id], "reason_class": "other", "reason": "x"}),
    )
    .unwrap_err();
    assert_eq!(err.code, "E_REDACTION_REASON");
    // the quarantine listing is the engine's, and the cleanup is unchanged
    let store = d.path().join(".rdy/store");
    std::fs::write(store.join("segments/seg-000000.log.torn-8"), b"x").unwrap();
    std::fs::create_dir(store.join("index.redb.damaged-8")).unwrap();
    rdy_store::pio::symlink("/nonexistent/rdx5", store.join("index.redb.damaged-9")).unwrap();
    assert_eq!(
        quarantine(d.path()),
        rdy_engine::quarantine::names(d.path())
    );
    let cleaned = clean_quarantine(d.path());
    assert_eq!(
        cleaned.removed,
        vec!["segments/seg-000000.log.torn-8".to_string()]
    );
    assert_eq!(
        cleaned
            .skipped
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>(),
        ["index.redb.damaged-8", "index.redb.damaged-9"]
    );
}

/// The profile request every refusal below changes one thing of.
fn profile_args(parent: &str, select: &str) -> Value {
    json!({"key": "site", "parent": parent, "title": "Site", "audience": "public", "select": [select]})
}

#[test]
fn pub5_profile_create_is_strict_and_uses_normal_write_rules() {
    let (d, e) = project();
    let s = human();
    let guide = doc(&e, "guide")["created"]["$d"]
        .as_str()
        .unwrap()
        .to_string();
    let other = doc(&e, "other")["created"]["$d"]
        .as_str()
        .unwrap()
        .to_string();
    let c = cx(&e, &s, d.path());
    let end = e.read().seq();

    // an unknown request key fails before the write, and the nearest key is named
    let mut args = profile_args(&guide, &other);
    let list = args.as_object_mut().unwrap().remove("select").unwrap();
    args["selects"] = list;
    let err = dispatch(&c, "new_profile", args).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert_eq!(err.message, "new_profile: unknown field \"selects\"");
    assert_eq!(
        err.fix,
        "did you mean \"select\"? the fields are key, parent, title, audience, select, description, trail, view"
    );
    // a required key left out is the op's shape error
    let mut args = profile_args(&guide, &other);
    args.as_object_mut().unwrap().remove("title");
    let err = dispatch(&c, "new_profile", args).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert!(err.message.contains("missing field `title`"), "{err}");
    // a parent that is no block, and the schema's refusal of a wrong audience, come from the
    // write path
    let err = dispatch(&c, "new_profile", profile_args("d-ZZZZZ", &other)).unwrap_err();
    assert_ne!(err.code, "E_VIEW_OWNER", "{err}");
    let mut args = profile_args(&guide, &other);
    args["audience"] = json!("everyone");
    let err = dispatch(&c, "new_profile", args).unwrap_err();
    assert_eq!(err.code, "E_VALIDATION", "{err}");
    // view ownership: an agent never writes the human's view
    let a = Session::agent("agent:a".into(), Some("r1".into()), Role::Writer).unwrap();
    let mut args = profile_args(&guide, &other);
    args["view"] = json!("work");
    let err = dispatch(&cx(&e, &a, d.path()), "new_profile", args).unwrap_err();
    assert_eq!(err.code, "E_VIEW_OWNER", "{err}");
    assert_eq!(e.read().seq(), end, "every refusal wrote nothing");

    // the same request, valid: one create of a profile, the ordinary write result, and a change
    // message of exactly `new publication profile site`
    let v = dispatch(&c, "new_profile", profile_args(&guide, &other)).unwrap();
    assert_eq!(v["view"], "work");
    let id = v["created"]["$profile"].as_str().unwrap().to_string();
    assert!(id.starts_with("pf-"), "{id}");
    assert!(e.read().seq() > end);
    let st = e.read();
    let b = st
        .block(&Scope::View("work".into()), &id.parse().unwrap())
        .unwrap();
    assert_eq!(b.block_type, "publication_profile");
    assert_eq!(
        b.parent.as_ref().map(|p| p.to_string()),
        Some(guide.clone())
    );
    assert_eq!(b.fields["key"].as_str(), Some("site"));
    assert!(!b.fields.contains_key("trail"), "{:?}", b.fields);
    assert!(b.body.is_empty() && b.links.is_empty());
    let change: rdy_model::Hash = v["change"].as_str().unwrap().parse().unwrap();
    let ch: rdy_model::Change = st
        .reader()
        .get_typed(rdy_store::kinds::CHANGE, &change)
        .unwrap();
    assert_eq!(ch.message, "new publication profile site");
    assert_eq!(ch.ops.len(), 1);
}

/// pub9: the `publication_check` op reads one snapshot for every session role, refuses an unknown
/// key by name, takes only canon, tags and landings, and writes nothing, even when the policy
/// result is blocked.
#[test]
fn pub9_publication_check_op_is_strict_read_only_and_open_to_every_role() {
    let (d, e) = project();
    let s = human();
    let w = write_typed(&e, |r| {
        let ops = serde_json::from_value(json!([
            {"op": "create", "type": "doc", "id": "$a", "fields": {"name": "a", "title": "A", "doc_type": "page"}},
            {"op": "create", "type": "doc", "id": "$out", "fields": {"name": "out", "title": "Out", "doc_type": "page"}},
            {"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "admin", "title": "Admin", "doc_type": "page"}}
        ]))
        .unwrap();
        r.write(&human(), WriteRequest { view: "work".into(), ops, justification: None, message: String::new() })
    })
    .unwrap();
    let (a, out, admin) = (
        w["created"]["$a"].as_str().unwrap().to_string(),
        w["created"]["$out"].as_str().unwrap().to_string(),
        w["created"]["$admin"].as_str().unwrap().to_string(),
    );
    write_typed(&e, move |r| {
        let ops = serde_json::from_value(json!([
            {"op": "create", "type": "prose", "parent": a, "body": format!("See {{{{{out}}}}}.")},
            {"op": "create", "type": "publication_profile", "parent": admin,
             "fields": {"key": "open", "title": "Open", "audience": "public", "select": [a]}}
        ]))
        .unwrap();
        r.write(
            &human(),
            WriteRequest {
                view: "work".into(),
                ops,
                justification: None,
                message: String::new(),
            },
        )?;
        let approver = Session::human("human:t".into(), Role::Approver).unwrap();
        let p = r.propose(&human(), "work", "pub", Some("summary"))?;
        r.land(&approver, &p.id)
    })
    .unwrap();
    let c = cx(&e, &s, d.path());
    let end = e.read().seq();

    // every role inspects; a blocked policy is a result
    for role in [Role::Reader, Role::Writer, Role::Reviewer, Role::Approver] {
        let who = Session::human("human:t".into(), role).unwrap();
        let v = dispatch(
            &cx(&e, &who, d.path()),
            "publication_check",
            json!({"profile": "open"}),
        )
        .unwrap();
        assert_eq!(v["references"]["status"], "blocked", "{role:?}: {v}");
        assert_eq!(v["warnings"], json!([]));
        assert_eq!(v["scope"]["kind"], "canon");
    }
    // the closed keys: a misspelt one is named, a missing profile is the op's shape error
    let err = dispatch(
        &c,
        "publication_check",
        json!({"profile": "open", "againts": "canon"}),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert_eq!(err.message, "publication_check: unknown field \"againts\"");
    assert!(err.fix.starts_with("did you mean \"against\"?"), "{err}");
    let err = dispatch(&c, "publication_check", json!({})).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert!(err.message.contains("missing field `profile`"), "{err}");
    // an existing view is a candidate (D-CWC91), and still no baseline
    let v = dispatch(
        &c,
        "publication_check",
        json!({"profile": "open", "scope": "view:work"}),
    )
    .unwrap();
    assert_eq!(
        v["scope"],
        json!({"kind": "view", "landing": null, "view": "work"}),
        "{v}"
    );
    assert_eq!(v["references"]["status"], "blocked", "{v}");
    let err = dispatch(
        &c,
        "publication_check",
        json!({"profile": "open", "against": "view:work"}),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert_eq!(
        err.message,
        "Publication check against must be canon, tag:<name>, or landing:<hash>."
    );
    assert_eq!(e.read().seq(), end, "no check wrote anything");
}

/// rf5 (D-Z8P09): new_finding and new_source are strict, create one block through the ordinary
/// write in the bound view, and resolve each evidence source (an id, key or path) to a full
/// reference.
#[test]
fn rf5_new_finding_and_new_source_use_the_write_path() {
    let (d, e) = project();
    let s = human();
    let reg = doc(&e, "register")["created"]["$d"]
        .as_str()
        .unwrap()
        .to_string();
    let c = cx(&e, &s, d.path());
    let end = e.read().seq();
    let err = dispatch(
        &c,
        "new_finding",
        json!({"statment": "S", "evidence": [{"quote": "Q"}]}),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT, "{err}");
    assert_eq!(err.message, "new_finding: unknown field \"statment\"");
    assert_eq!(
        err.fix,
        "did you mean \"statement\"? the fields are statement, evidence, parent, view"
    );
    let err = dispatch(
        &c,
        "new_source",
        json!({"title": "T", "kind": "release", "locater": "v2"}),
    )
    .unwrap_err();
    assert_eq!(err.message, "new_source: unknown field \"locater\"");
    assert_eq!(
        err.fix,
        "did you mean \"locator\"? the fields are title, kind, locator, version, parent, view"
    );
    // an evidence source that names nothing is refused before the write
    let err = dispatch(
        &c,
        "new_finding",
        json!({"statement": "S", "evidence": [{"source": "S-ZZZZZ"}], "parent": reg}),
    )
    .unwrap_err();
    assert_ne!(err.code, "E_INTERNAL", "{err}");
    assert_eq!(e.read().seq(), end, "every refusal wrote nothing");

    let v = dispatch(
        &c,
        "new_source",
        json!({"title": "Release 2", "kind": "release", "locator": "v2", "version": "2.0", "parent": reg}),
    )
    .unwrap();
    assert_eq!(v["view"], "work");
    let src = v["created"]["$source"].as_str().unwrap().to_string();
    assert!(src.starts_with("S-"), "{v}");
    let v = dispatch(
        &c,
        "new_finding",
        json!({"statement": "The release changed retention.", "parent": reg,
            "evidence": [{"quote": "A", "question": "Q?"}, {"source": src}]}),
    )
    .unwrap();
    let f = v["created"]["$finding"].as_str().unwrap().to_string();
    let st = e.read();
    let scope = Scope::View("work".into());
    let b = st.block(&scope, &f.parse().unwrap()).unwrap();
    assert_eq!(b.block_type, "finding");
    assert_eq!(b.parent.as_ref().map(|p| p.to_string()), Some(reg.clone()));
    assert_eq!(
        rdy_engine::field_json(&b.fields["evidence"]),
        json!([{"quote": "A", "question": "Q?"}, {"source": format!("{{{{{src}}}}}")}])
    );
    let sb = st.block(&scope, &src.parse().unwrap()).unwrap();
    assert_eq!(sb.field_str("version"), Some("2.0"));
    // no file is written beside the project
    assert!(!d.path().join("register.yaml").exists());
}

/// ndh2 (D-P3YD5): with no parent and no decision home, new_source creates the source at the
/// project root.
#[test]
fn ndh2_rdy_new_source_without_parent_or_home_sits_at_the_root() {
    let (d, e) = project();
    let s = human();
    let c = cx(&e, &s, d.path());
    let v = dispatch(
        &c,
        "new_source",
        json!({"title": "Release 2", "kind": "release", "locator": "v2"}),
    )
    .unwrap();
    let src = v["created"]["$source"].as_str().unwrap().to_string();
    let st = e.read();
    let b = st
        .block(&Scope::View("work".into()), &src.parse().unwrap())
        .unwrap();
    assert_eq!(b.block_type, "source");
    assert_eq!(b.parent, None);
}

/// rf5 fix round 1 (D-Z8P09): under a stable parent, new_finding and new_source brief the
/// effective parent themselves (the decision home for a missing parent, else the parent given),
/// as reaffirm and repin do, so the write's briefing check passes without a token from the
/// caller. The check itself stays the engine's: a plain write of the same op is still refused.
#[test]
fn rf5_new_finding_and_new_source_brief_a_stable_parent() {
    let (d, e) = project();
    let s = human();
    let made = write_typed(&e, move |r| {
        let ops = serde_json::from_value(json!([
            {"op": "create", "type": "doc", "id": "$reg", "fields": {"name": "register", "title": "Register", "doc_type": "decisions-log", "lifecycle": "stable"}},
            {"op": "create", "type": "doc", "id": "$log", "fields": {"name": "log", "title": "Log", "doc_type": "decisions-log", "lifecycle": "stable"}}
        ]))
        .unwrap();
        r.write(&human(), WriteRequest { view: "work".into(), ops, justification: None, message: String::new() })
    })
    .unwrap();
    let reg = made["created"]["$reg"].as_str().unwrap().to_string();
    let log = made["created"]["$log"].as_str().unwrap().to_string();
    // the engine's check holds: an unbriefed create under the stable parent is refused
    let unbriefed = write_typed(&e, {
        let reg = reg.clone();
        move |r| {
            let ops = rdy_engine::parse_ops(vec![json!({"op": "create", "type": "source", "id": "$s", "parent": reg, "fields": {"title": "T", "kind": "release", "locator": "v1"}})])?;
            r.write(&human(), WriteRequest { view: "work".into(), ops, justification: None, message: String::new() })
        }
    })
    .unwrap_err();
    assert_eq!(unbriefed.code, "E_BRIEF_REQUIRED", "{unbriefed}");
    let c = cx(&e, &s, d.path());

    // an explicit stable parent
    let v = dispatch(
        &c,
        "new_source",
        json!({"title": "Release 2", "kind": "release", "locator": "v2", "parent": log}),
    )
    .unwrap();
    let src = v["created"]["$source"].as_str().unwrap().to_string();
    let v = dispatch(
        &c,
        "new_finding",
        json!({"statement": "The release changed retention.", "parent": log,
            "evidence": [{"quote": "Retention is now seven days."}, {"source": src}]}),
    )
    .unwrap();
    let f = v["created"]["$finding"].as_str().unwrap().to_string();
    for id in [&src, &f] {
        let b = e
            .read()
            .block(&Scope::View("work".into()), &id.parse().unwrap())
            .unwrap();
        assert_eq!(b.parent.as_ref().map(|p| p.to_string()), Some(log.clone()));
    }

    // the stable decision home, for a missing parent
    let cfg = d.path().join(".rdy.yaml");
    let text = std::fs::read_to_string(&cfg).unwrap() + "decisions:\n  home: register\n";
    std::fs::write(&cfg, text).unwrap();
    write_typed(&e, |r| r.reload_pack().map(|_| ())).unwrap();
    let v = dispatch(
        &c,
        "new_source",
        json!({"title": "Release 3", "kind": "release", "locator": "v3"}),
    )
    .unwrap();
    let src = v["created"]["$source"].as_str().unwrap().to_string();
    let v = dispatch(
        &c,
        "new_finding",
        json!({"statement": "The release changed retention again.",
            "evidence": [{"quote": "Retention is now one day."}]}),
    )
    .unwrap();
    let f = v["created"]["$finding"].as_str().unwrap().to_string();
    for id in [&src, &f] {
        let b = e
            .read()
            .block(&Scope::View("work".into()), &id.parse().unwrap())
            .unwrap();
        assert_eq!(b.parent.as_ref().map(|p| p.to_string()), Some(reg.clone()));
    }
}

/// rf12 (D-1876T): the `trace` op takes `{id, scope?, depth?, detail?, max_tokens?}` and nothing
/// else, reads like `rdy_trace` (the same refusals, the same reply), and writes nothing.
#[test]
fn rf12_the_trace_op_is_strict_and_reads_the_engine() {
    let (d, e) = project();
    let s = human();
    let w = doc(&e, "a");
    let id = w["created"]["$d"].as_str().unwrap().to_string();
    let c = cx(&e, &s, d.path());
    let log_end = || {
        e.write(Box::new(|r| {
            Ok(json!(format!("{:?}", r.store().log_end())))
        }))
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
    };
    let before = log_end();
    // canon is the default scope, and the doc is only in the work view
    let err = dispatch(&c, "trace", json!({"id": id})).unwrap_err();
    assert_eq!(err.code, "E_UNKNOWN_BLOCK", "{err}");
    assert_eq!(err.fix, "check the id with rdy_search", "{err}");
    let v = dispatch(&c, "trace", json!({"id": id, "scope": "work"})).unwrap();
    assert_eq!(v["id"], id);
    assert_eq!(v["block_type"], "doc");
    for k in [
        "governing",
        "sources",
        "decisions",
        "premises",
        "edges",
        "questions",
        "frontier",
    ] {
        assert_eq!(v[k], json!([]), "{k}: {v}");
    }
    assert_eq!(v["ungrounded"], false, "{v}");
    assert_eq!(
        v["introduced"],
        Value::Null,
        "an unlanded block has no introduction"
    );
    for k in ["truncated", "omitted"] {
        assert!(v.get(k).is_none(), "{k}: {v}");
    }
    // every parameter parses
    dispatch(
        &c,
        "trace",
        json!({"id": id, "scope": "work", "depth": 8, "detail": true, "max_tokens": 100_000}),
    )
    .unwrap();
    // strict: an unknown key names the nearest known one, a wrong shape names the args
    let err = dispatch(
        &c,
        "trace",
        json!({"id": id, "scope": "work", "detial": true}),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT);
    assert_eq!(err.message, "trace: unknown field \"detial\"");
    assert!(err.fix.starts_with("did you mean \"detail\"?"), "{err}");
    for args in [
        json!({}),
        json!({"id": id, "depth": "3"}),
        json!({"id": id, "detail": "yes"}),
        json!({"id": id, "max_tokens": -1}),
    ] {
        let err = dispatch(&c, "trace", args.clone()).unwrap_err();
        assert_eq!(err.code, E_BAD_INPUT, "{args}");
        assert!(err.message.starts_with("trace: "), "{args}: {err}");
        assert_eq!(
            err.fix, "args for trace: {id, scope?, depth?, detail?, max_tokens?}",
            "{args}"
        );
    }
    // the closed depth range, signed
    for depth in [-1i64, 0, 9] {
        let err = dispatch(
            &c,
            "trace",
            json!({"id": id, "scope": "work", "depth": depth}),
        )
        .unwrap_err();
        assert_eq!(err.code, E_BAD_INPUT);
        assert_eq!(err.message, format!("depth {depth} is outside 1 to 8"));
        assert_eq!(err.fix, "pass a depth from 1 to 8");
    }
    // the token limit, with the read boundaries' text
    let err = dispatch(
        &c,
        "trace",
        json!({"id": id, "scope": "work", "max_tokens": 100_001}),
    )
    .unwrap_err();
    assert_eq!(err.code, "E_LIMIT");
    assert_eq!(err.message, "max_tokens 100001 is over the limit of 100000");
    assert_eq!(
        err.fix,
        "ask for at most 100000 tokens and page through the rest"
    );
    // a pinned version and a different scope clash; an unknown scope is not found
    let err = dispatch(
        &c,
        "trace",
        json!({"id": format!("{id}@v1"), "scope": "work"}),
    )
    .unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT);
    assert_eq!(
        err.fix,
        "use the pinned version, or read the bare id with a scope"
    );
    let err = dispatch(&c, "trace", json!({"id": id, "scope": "nope"})).unwrap_err();
    assert_eq!(err.code, "E_NOT_FOUND", "{err}");
    assert_eq!(log_end(), before, "a trace writes nothing");
}

/// mh7: the `compact` op takes `{dry_run?}` and nothing else, refuses a reader before it reads,
/// and reports the same fields for a dry run and a real run.
#[test]
fn mh7_the_compact_op_is_strict_and_guards_the_role() {
    let (d, e) = project();
    let human = human();
    doc(&e, "a");
    let c = cx(&e, &human, d.path());
    for args in [
        json!({"dry_runn": true}),
        json!({"dry_run": "yes"}),
        json!([]),
    ] {
        let err = dispatch(&c, "compact", args.clone()).unwrap_err();
        assert_eq!(err.code, rdy_engine::E_BAD_INPUT, "{args}: {err}");
    }
    let reader = Session {
        role: rdy_model::Role::Reader,
        ..human.clone()
    };
    let err = dispatch(&cx(&e, &reader, d.path()), "compact", json!({})).unwrap_err();
    assert_eq!(err.code, rdy_engine::E_PERMISSION);
    assert_eq!(err.message, "role Reader cannot compact");
    assert_eq!(err.fix, "start the session as a writer");
    let dry = dispatch(&c, "compact", json!({"dry_run": true})).unwrap();
    let real = dispatch(&c, "compact", json!({})).unwrap();
    let keys = |v: &serde_json::Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&dry), keys(&real));
    assert_eq!(dry["punched_bytes"], 0);
    assert_eq!(dry["log_bytes"], real["log_bytes"]);
    assert_eq!(dry["by_kind"], real["by_kind"]);
}

/// Runs the real `dispatch` for a ctl connection over the seam's own endpoint. A request's
/// `as` key (taken out before dispatch) picks the role, as a session's role does in the server.
struct OpsOverPipe {
    engine: Local,
    dir: std::path::PathBuf,
}

impl rdy_daemon::Handler for OpsOverPipe {
    fn ctl(
        &self,
        _s: &rdy_daemon::SessionInfo,
        mut r: rdy_daemon::CtlRequest,
        agent: std::sync::Arc<dyn rdy_engine::signing_crypto::SigningAgent>,
    ) -> Result<Value, ErrorReply> {
        let role = match r.args.as_object_mut().and_then(|o| o.remove("as")) {
            Some(Value::String(x)) if x == "reader" => Role::Reader,
            _ => Role::Writer,
        };
        let session = Session::human("human:t".into(), role).unwrap();
        let c = OpContext {
            engine: &self.engine,
            session: &session,
            human: "human:t",
            cwd: &self.dir,
            agent: &*agent,
        };
        dispatch(&c, &r.op, r.args).map_err(ErrorReply::from)
    }
}

#[tokio::test]
async fn wx21c_pipe_ops_keep_roles_errors_and_results() {
    use std::sync::Arc;
    let dir = common::short_tempdir();
    drop(Rdy::init(dir.path(), "rdy-standard").unwrap());
    let r = common::open_for_bind(dir.path());
    std::fs::write(dir.path().join("chart.png"), b"\x89PNG chart").unwrap();
    let handler = Arc::new(OpsOverPipe {
        engine: Local::new(r),
        dir: dir.path().to_path_buf(),
    });
    let run = rdy_daemon::RunDir::of_project(dir.path());
    let mut d = rdy_daemon::Daemon::new(
        rdy_daemon::DaemonConfig::new(run.clone(), "1.0.0".to_string()),
        handler,
    );
    d.bind().await.expect("bind");
    let (handle, readiness) = (d.handle(), d.readiness());
    readiness.ready();
    let task = tokio::spawn(d.run());
    let (mut c, first) =
        common::connect_with(&run, &common::hello("1.0.0", "ctl", dir.path())).await;
    let first: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(first["status"], json!("ready"), "{first}");

    // a result: the writer's blob is stored, and the reply carries the same fields as dispatch
    let v = common::ctl(&mut c, 1, "wc_put_blob", json!({"path": "chart.png"})).await;
    assert_eq!(v["ok"]["bytes"], 10, "{v}");
    assert_eq!(v["ok"]["hash"].as_str().unwrap().len(), 64, "{v}");
    // a role: the same op is refused to a reader, with the engine's code
    let v = common::ctl(
        &mut c,
        2,
        "wc_put_blob",
        json!({"path": "chart.png", "as": "reader"}),
    )
    .await;
    assert_eq!(v["error"]["code"], rdy_engine::E_PERMISSION, "{v}");
    // strict input: an unknown key is refused
    let v = common::ctl(
        &mut c,
        3,
        "wc_put_blob",
        json!({"path": "chart.png", "x": 1}),
    )
    .await;
    assert_eq!(v["error"]["code"], E_BAD_INPUT, "{v}");
    // an unknown op names the real ops
    let v = common::ctl(&mut c, 4, "frobnicate", json!({})).await;
    assert_eq!(v["error"]["code"], E_BAD_INPUT, "{v}");
    assert!(
        v["error"]["fix"].as_str().unwrap().contains("status"),
        "{v}"
    );
    drop(c);
    handle.stop();
    task.await.unwrap().unwrap();
    dir.close().unwrap();
}

/// D-CRXNA: the status names each upgrade backup beside the store with its size; a project with
/// none has no member.
#[test]
fn crxna_status_lists_upgrade_backups_with_their_size() {
    let (d, e) = project();
    let s = human();
    let v = dispatch(&cx(&e, &s, d.path()), "status", json!({})).unwrap();
    assert!(v.get("upgrade_backups").is_none(), "{v}");
    let name = format!(".store-upgrade-{}-{}", "a".repeat(64), "b".repeat(64));
    let backup = d.path().join(".rdy").join(&name);
    std::fs::create_dir_all(backup.join("store/segments")).unwrap();
    std::fs::write(backup.join("backup.json"), b"{}").unwrap();
    std::fs::write(backup.join("store/segments/seg-000000.log"), [7u8; 100]).unwrap();
    // not a backup: a file with the prefix, and an unrelated directory
    std::fs::write(d.path().join(".rdy/.store-upgrade-x"), b"x").unwrap();
    std::fs::create_dir(d.path().join(".rdy/other")).unwrap();
    let v = dispatch(&cx(&e, &s, d.path()), "status", json!({})).unwrap();
    assert_eq!(
        v["upgrade_backups"],
        json!([{"name": name, "bytes": 102}]),
        "{v}"
    );
}

/// A local pack named `name` that lowers `unjustified_change`, which a status warns of
/// (D-ME2HD).
fn lax_pack(name: &str) -> String {
    format!(
        "name: {name}\nversion: \"1\"\nextends: rdy-standard\ntensions:\n  unjustified_change: advisory\n"
    )
}

/// A project config that names `pack`, with an unknown key (a config warning) and a share
/// remote (the hub settings a status reads for its floor rows).
fn counted_config(pack: &str) -> String {
    format!(
        "pack: {pack}\ncolour: blue\nremotes:\n  origin: {{url: \"https://hub.example.com/p\", mode: share}}\n"
    )
}

/// A project whose status has something to read in each part it can without a hub: the pack
/// `lax`, an unknown config key, a share remote with a recorded floor, a landing under a tag
/// and a view with pending changes.
fn counted_project() -> (tempfile::TempDir, Local) {
    let dir = tempfile::tempdir().unwrap();
    drop(Rdy::init(dir.path(), "rdy-standard").unwrap());
    std::fs::write(dir.path().join(".rdy/packs/lax.yaml"), lax_pack("lax")).unwrap();
    std::fs::write(dir.path().join(".rdy.yaml"), counted_config("lax")).unwrap();
    let e = Local::new(Rdy::open(dir.path()).unwrap());
    doc(&e, "a");
    write_typed(&e, |r| {
        let approver = Session::human("human:t".into(), Role::Approver).unwrap();
        let p = r.propose(&human(), "work", "p", Some("test summary"))?;
        r.land_report(&approver, &p.id)?;
        r.tag(&approver, "v1.0.0", None, None)
    })
    .unwrap();
    doc(&e, "b");
    let floor = dir.path().join(".rdy/run/hub-floor");
    std::fs::create_dir_all(&floor).unwrap();
    std::fs::write(
        floor.join("origin.json"),
        r#"{"rdy":"0.1.0","core_features":[],"at":"2026-01-01T00:00:00Z","url":"https://hub.example.com/p"}"#,
    )
    .unwrap();
    (dir, e)
}

/// One `status` read: its reply and what it cost, counted.
struct CountedStatus {
    reply: Value,
    /// Opens of the project's `.rdy.yaml`.
    config_opens: u64,
    /// Opens of the user config, by the path the environment names.
    user_opens: u64,
    /// Opens of the project's `.rdy/local.yaml`.
    local_opens: u64,
    pack_resolves: u64,
    index_reads: u64,
}

/// The opens of the settings file at `path` on this thread so far, by the path it was opened as
/// (a path and its canonical form count as one file).
fn opens_of(path: &std::path::Path) -> u64 {
    let want = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    rdy_engine::config_levels::config_file_opens_on_this_thread()
        .into_iter()
        .filter(|(p, _)| p.canonicalize().unwrap_or_else(|_| p.clone()) == want)
        .map(|(_, n)| n)
        .sum()
}

fn counted_status(e: &dyn Engine, cwd: &std::path::Path) -> CountedStatus {
    let s = human();
    let c = cx(e, &s, cwd);
    user_config_home();
    let state = e.read();
    let root = e.root();
    let user_file = rdy_engine::config_levels::user_file_from_env().expect("a user config path");
    let local_file = root.join(".rdy/local.yaml");
    let index_reads = state.reader().index_read_transactions();
    let config_opens = rdy_engine::config_levels::project_file_opens_on_this_thread();
    let user_opens = opens_of(&user_file);
    let local_opens = opens_of(&local_file);
    let pack_resolves = rdy_engine::pack_resolves_on_this_thread();
    let reply = dispatch(&c, "status", json!({})).unwrap();
    CountedStatus {
        config_opens: rdy_engine::config_levels::project_file_opens_on_this_thread() - config_opens,
        user_opens: opens_of(&user_file) - user_opens,
        local_opens: opens_of(&local_file) - local_opens,
        pack_resolves: rdy_engine::pack_resolves_on_this_thread() - pack_resolves,
        index_reads: state.reader().index_read_transactions() - index_reads,
        reply,
    }
}

/// Points the user config at a directory of this test process's own, and writes the user config
/// there: a mapping that sets nothing a status shows. Every test of this binary that reads the
/// user config reads this one.
fn user_config_home() -> &'static std::path::Path {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("rdy")).unwrap();
        std::fs::write(dir.path().join("rdy/config.yaml"), "serve:\n  ui: true\n").unwrap();
        // SAFETY: the std environment is locked for each read and write, and this runs once,
        // before any test of this binary needs the user config's place
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", dir.path());
        }
        dir
    })
    .path()
}

/// The status reply's `W_PACK_SEVERITY` lines.
fn pack_warnings_of(reply: &Value) -> Vec<&str> {
    reply["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter(|w| w.starts_with("W_PACK_SEVERITY: "))
        .collect()
}

fn lax_warning(name: &str) -> String {
    format!(
        "W_PACK_SEVERITY: pack {name} lowers unjustified_change in stable content; rdy keeps it blocking; remove the unjustified_change severity from the pack"
    )
}

/// A status read opens `.rdy.yaml` once: the config warnings, the pack warnings and the hub
/// settings of the floor rows read the same bytes.
#[test]
fn r67038_status_reads_config_once() {
    let (d, e) = counted_project();
    for i in 0..3 {
        let read = counted_status(&e, d.path());
        assert_eq!(read.config_opens, 1, "read {i}");
        // each part still answers from those bytes
        let warnings = read.reply["warnings"].to_string();
        assert!(warnings.contains("W_CONFIG_UNKNOWN"), "{warnings}");
        assert_eq!(pack_warnings_of(&read.reply), [lax_warning("lax")]);
        assert_eq!(
            read.reply["hub_floors"][0]["remote"], "origin",
            "{}",
            read.reply
        );
    }
}

/// A status read resolves the pack once for the bytes of `.rdy.yaml` and of the pack files; the
/// warning still follows the files on disk at the time of the read, never the pack the engine
/// holds.
#[test]
fn r67038_status_resolves_pack_once_per_content() {
    let (d, e) = counted_project();
    let expect = |resolves: u64, warnings: &[String], what: &str| {
        let read = counted_status(&e, d.path());
        assert_eq!(read.pack_resolves, resolves, "{what}");
        assert_eq!(pack_warnings_of(&read.reply), warnings, "{what}");
        assert_eq!(read.reply["pack"], "lax", "{what}: the engine's pack holds");
    };
    let lax = [lax_warning("lax")];
    expect(1, &lax, "the first read");
    expect(0, &lax, "the second read");
    expect(0, &lax, "the third read");
    // the config changes and names another pack: the warning follows the new file
    std::fs::write(d.path().join(".rdy/packs/other.yaml"), lax_pack("other")).unwrap();
    std::fs::write(d.path().join(".rdy.yaml"), counted_config("other")).unwrap();
    let other = [lax_warning("other")];
    expect(1, &other, "after the config changed");
    expect(0, &other, "the changed config, again");
    // a pack file changes alone: the pack no longer lowers the kind
    std::fs::write(
        d.path().join(".rdy/packs/other.yaml"),
        "name: other\nversion: \"2\"\nextends: rdy-standard\n",
    )
    .unwrap();
    expect(1, &[], "after the pack file changed");
    expect(0, &[], "the changed pack file, again");
    // a config that names no pack there is: no warning, and the answer is kept too
    std::fs::write(d.path().join(".rdy.yaml"), counted_config("absent")).unwrap();
    expect(1, &[], "an unknown pack");
    expect(0, &[], "an unknown pack, again");
}

/// The index read transactions of one status read: every part reads through one.
const STATUS_INDEX_READS: u64 = 1;

#[test]
fn r67038_status_one_read_transaction() {
    let (d, e) = counted_project();
    // the first read of a newly published state fills its caches in the same transaction
    for i in 0..3 {
        assert_eq!(
            counted_status(&e, d.path()).index_reads,
            STATUS_INDEX_READS,
            "read {i}"
        );
    }
    doc(&e, "c");
    for i in 0..2 {
        assert_eq!(
            counted_status(&e, d.path()).index_reads,
            STATUS_INDEX_READS,
            "after a write, read {i}"
        );
    }
}

/// A project a daemon serves, whose status has each config file to read: `.rdy.yaml` (an unknown
/// key and a share remote), `.rdy/local.yaml` (MCP over HTTP on) and the user config. HTTP facts
/// are initialized, so the status asks the daemon for them.
fn daemon_counted_project() -> (
    tempfile::TempDir,
    std::sync::Arc<rdy_daemon::Shared>,
    rdy_daemon::Daemon,
) {
    use std::sync::Arc;
    user_config_home();
    let dir = tempfile::tempdir().unwrap();
    drop(Rdy::init(dir.path(), "rdy-standard").unwrap());
    std::fs::write(dir.path().join(".rdy/packs/lax.yaml"), lax_pack("lax")).unwrap();
    std::fs::write(dir.path().join(".rdy.yaml"), counted_config("lax")).unwrap();
    std::fs::write(
        dir.path().join(".rdy/local.yaml"),
        "serve:\n  mcp_http: true\n",
    )
    .unwrap();
    let floor = dir.path().join(".rdy/run/hub-floor");
    std::fs::create_dir_all(&floor).unwrap();
    std::fs::write(
        floor.join("origin.json"),
        r#"{"rdy":"0.1.0","core_features":[],"at":"2026-01-01T00:00:00Z","url":"https://hub.example.com/p"}"#,
    )
    .unwrap();
    let shared = rdy_daemon::Shared::new(Rdy::open(dir.path()).unwrap());
    let handler = rdy_daemon::serve::ServeHandler::new(Arc::clone(&shared), None);
    let daemon = rdy_daemon::Daemon::new(
        rdy_daemon::DaemonConfig::new(rdy_daemon::RunDir::of_project(dir.path()), "t".into()),
        Arc::new(handler),
    );
    assert!(shared.http.set(daemon.handle().http_admission()).is_ok());
    (dir, shared, daemon)
}

/// A status read through a daemon opens each config file once: the config warnings, the hub
/// floors and MCP over HTTP's setting take the three files from one read. The control, an engine
/// with no daemon, reads each once as well.
#[test]
fn r6806_daemon_status_reads_each_config_once() {
    let (d, shared, _daemon) = daemon_counted_project();
    let engine = shared.engine();
    for i in 0..3 {
        let read = counted_status(&*engine, d.path());
        assert_eq!(
            (read.config_opens, read.user_opens, read.local_opens),
            (1, 1, 1),
            "daemon read {i}: project, user, local"
        );
        assert_eq!(read.reply["mcp_http"]["enabled"], true, "{}", read.reply);
        assert_eq!(read.reply["hub_floors"][0]["remote"], "origin");
        let warnings = read.reply["warnings"].to_string();
        assert!(warnings.contains("W_CONFIG_UNKNOWN"), "{warnings}");
    }
    shared.shutdown().unwrap();
    // the control: no daemon, no HTTP facts, and the same single reads
    let (d, e) = counted_project();
    std::fs::write(d.path().join(".rdy/local.yaml"), "serve:\n  ui: true\n").unwrap();
    for i in 0..3 {
        let read = counted_status(&e, d.path());
        assert_eq!(
            (read.config_opens, read.user_opens, read.local_opens),
            (1, 1, 1),
            "local read {i}: project, user, local"
        );
        assert!(read.reply.get("mcp_http").is_none(), "{}", read.reply);
    }
}

/// A status through a daemon sees the next change of each file it can change without disturbing
/// the other tests of this binary (they share the user config): the files are read again every
/// time, and the facts present are the facts of the files as they are.
#[test]
fn r6806_daemon_status_sees_next_config_change() {
    let (d, shared, _daemon) = daemon_counted_project();
    let engine = shared.engine();
    let warnings = |v: &Value| v["warnings"].to_string();
    let first = counted_status(&*engine, d.path());
    assert_eq!(first.reply["mcp_http"]["enabled"], true, "{}", first.reply);
    assert!(warnings(&first.reply).contains("colour"), "{}", first.reply);
    assert_eq!(first.reply["hub_floors"][0]["remote"], "origin");

    // the local file turns MCP over HTTP off
    std::fs::write(
        d.path().join(".rdy/local.yaml"),
        "serve:\n  mcp_http: false\n",
    )
    .unwrap();
    let next = counted_status(&*engine, d.path());
    assert_eq!(next.reply["mcp_http"]["enabled"], false, "{}", next.reply);
    assert_eq!(next.reply["hub_floors"], first.reply["hub_floors"]);
    assert_eq!(warnings(&next.reply), warnings(&first.reply));
    assert_eq!(
        (next.config_opens, next.user_opens, next.local_opens),
        (1, 1, 1)
    );

    // the project file drops its unknown key and its remote, and gains another unknown key
    std::fs::write(d.path().join(".rdy.yaml"), "pack: lax\nshade: grey\n").unwrap();
    let next = counted_status(&*engine, d.path());
    let w = warnings(&next.reply);
    assert!(w.contains("shade") && !w.contains("colour"), "{w}");
    assert!(next.reply.get("hub_floors").is_none(), "{}", next.reply);
    assert_eq!(next.reply["mcp_http"]["enabled"], false);

    // the local file goes: MCP over HTTP is off by default, and the local file is not opened
    std::fs::remove_file(d.path().join(".rdy/local.yaml")).unwrap();
    let next = counted_status(&*engine, d.path());
    assert_eq!(next.reply["mcp_http"]["enabled"], false, "{}", next.reply);
    assert_eq!((next.config_opens, next.local_opens), (1, 0));

    // the local file returns with MCP over HTTP on
    std::fs::write(
        d.path().join(".rdy/local.yaml"),
        "serve:\n  mcp_http: true\n",
    )
    .unwrap();
    let next = counted_status(&*engine, d.path());
    assert_eq!(next.reply["mcp_http"]["enabled"], true, "{}", next.reply);
    assert_eq!((next.config_opens, next.local_opens), (1, 1));
    shared.shutdown().unwrap();
}

// both carry `#![allow(dead_code)]`: each build script uses a part of them
#[path = "../build_support.rs"]
mod build_support;
#[path = "../../rdy-engine/build/source_identity.rs"]
mod source_identity;

/// r68010: the engine's build id is the daemon's (the transition baseline record names it), and
/// both build helpers give one id for a source tree, and another one after a source changes.
#[test]
fn r68010_engine_build_matches_daemon() {
    assert_eq!(rdy_engine::BUILD, rdy_daemon::BUILD);
    let d = tempfile::tempdir().unwrap();
    let put = |rel: &str, bytes: &[u8]| {
        let p = d.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    };
    put("Cargo.toml", b"[workspace]");
    put("Cargo.lock", b"# lock");
    put("crates/x/src/lib.rs", b"pub fn x() {}");
    let ids = || {
        let daemon =
            build_support::source_build_inputs(d.path(), &build_support::LIMITS, &mut |_, _| {})
                .unwrap()
                .id;
        let engine = source_identity::source_build_inputs(
            d.path(),
            &source_identity::LIMITS,
            &mut |_, _| {},
        )
        .unwrap()
        .id;
        assert_eq!(engine, daemon);
        engine
    };
    let before = ids();
    put("crates/x/src/lib.rs", b"pub fn x() -> u8 { 1 }");
    let after = ids();
    assert_ne!(before, after, "a changed source changes the build");
}

mod r68010 {
    //! The daemon's reconcile after ready (`reconcile_soon`) under the transition baseline
    //! record (D-77GYQ): it logs what the full reconcile gives, reusing the open-move tables
    //! only when the record holds.
    use rdy_daemon::Shared;
    use rdy_engine::tensions::{DETECTORS, DetectCx, Detector, Found, TensionKind};
    use rdy_engine::transition_cache::{
        FirstBatchPath, FirstBatchReport, first_batch_for_tests, partial_history_for_tests,
        record_bytes_for_tests, set_record_bytes_for_tests, watch_first_batch_for_tests,
    };
    use rdy_engine::{Rdy, Session, WriteRequest};
    use rdy_model::{BlockId, Role};
    use rdy_store::transition::{Cause, TransitionsV1};
    use serde_json::{Value, json};
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn writer(view: &str) -> Session {
        Session::human(format!("human:{view}"), Role::Writer).unwrap()
    }

    fn put(r: &mut Rdy, view: &str, ops: Value) -> rdy_engine::WriteResult {
        r.write(
            &writer(view),
            WriteRequest {
                view: view.into(),
                ops: serde_json::from_value(ops).unwrap(),
                justification: None,
                message: String::new(),
            },
        )
        .unwrap_or_else(|e| panic!("write to {view}: {e}"))
    }

    fn upd(r: &mut Rdy, view: &str, id: &BlockId, body: &str) {
        put(
            r,
            view,
            json!([{"op": "update", "id": id.to_string(), "body": body}]),
        );
    }

    fn land(r: &mut Rdy, view: &str) {
        let p = r
            .propose(&writer(view), view, view, Some("test summary"))
            .unwrap();
        let approver = Session::human("human:founder".into(), Role::Approver).unwrap();
        r.land(&approver, &p.id).unwrap();
    }

    /// A landed doc; an open edit collision (`x`, `y` on `refunds`) and an open suspect (a
    /// claim that cites `terms`, after a landed update of `terms`). Returns `refunds`.
    fn fixture() -> (tempfile::TempDir, BlockId) {
        let d = tempfile::tempdir().unwrap();
        let mut r = Rdy::init(d.path(), "rdy-standard").unwrap();
        // the run directory a daemon's start leaves, with its start lock and the record's empty
        // file: the record goes only there
        std::fs::create_dir(d.path().join(".rdy/run")).unwrap();
        std::fs::write(d.path().join(".rdy/run/start.lock"), b"").unwrap();
        std::fs::write(d.path().join(".rdy/run/transition-baseline.json"), b"").unwrap();
        let w = put(
            &mut r,
            "base",
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
                {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
                {"op": "create", "type": "claim", "id": "$r", "parent": "$s", "body": "Refunds take a week."},
                {"op": "create", "type": "claim", "id": "$t", "parent": "$s", "body": "Terms renew yearly."}
            ]),
        );
        let id = |k: &str| BlockId::parse(&w.created[k]).unwrap();
        let (section, refunds, terms) = (id("$s"), id("$r"), id("$t"));
        put(
            &mut r,
            "base",
            json!([{"op": "create", "type": "claim", "parent": section.to_string(),
                    "body": format!("Renewal builds on {{{{{terms}}}}}.")}]),
        );
        land(&mut r, "base");
        upd(&mut r, "m", &terms, "Terms renew each year.");
        land(&mut r, "m");
        upd(&mut r, "x", &refunds, "Refunds take a week, by x.");
        upd(&mut r, "y", &refunds, "Refunds take a week, by y.");
        r.close().unwrap();
        (d, refunds)
    }

    /// Opens `dir` (after `before`), serves it, runs the reconcile after ready and returns its
    /// report, checked against the full reconcile.
    fn reconcile(dir: &Path, before: impl FnOnce(&mut Rdy)) -> FirstBatchReport {
        let mut r = Rdy::open(dir).unwrap();
        before(&mut r);
        let root = r.root().to_path_buf();
        watch_first_batch_for_tests(&root, true);
        let shared = Shared::new(r);
        shared.writer.reconcile_soon();
        // the writer serves in order: this read runs after the reconcile
        shared.writer.read(Box::new(|_| Ok(Value::Null))).unwrap();
        let rep = first_batch_for_tests(&root).expect("the reconcile's batch");
        let unlogged = shared
            .writer
            .read(Box::new(|r| Ok(json!(r.fsck()?.unlogged_moves))))
            .unwrap();
        shared.shutdown().unwrap();
        let full = rep.full.clone().expect("the shadow reconcile");
        assert_eq!(norm(&rep.logged), norm(&full), "{:?}", rep.path);
        assert_eq!(unlogged, json!(0), "{:?}", rep.path);
        rep
    }

    /// Each cause, each re-key pair, and the record without its clock reading.
    type Moves = (Vec<Cause>, Vec<(String, Option<String>)>, TransitionsV1);

    /// `rec`'s moves: each cause and re-key pair, and the record without its clock reading.
    fn norm(rec: &TransitionsV1) -> Moves {
        let mut causes = vec![];
        let mut rekeys = vec![];
        for m in rec.resolved.iter().chain(&rec.opened) {
            causes.push(m.why.cause);
            rekeys.push((m.tension.to_string(), m.rekey.map(|k| k.to_string())));
        }
        for m in rec.gone.iter().chain(&rec.new) {
            causes.push(m.why.cause);
        }
        let mut plain = rec.clone();
        plain.at_ms = 0;
        (causes, rekeys, plain)
    }

    fn json_record(dir: &Path, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) {
        let bytes = record_bytes_for_tests(dir).expect("a record");
        let mut v: serde_json::Map<String, Value> = serde_json::from_slice(&bytes).unwrap();
        edit(&mut v);
        set_record_bytes_for_tests(dir, Some(&serde_json::to_vec(&v).unwrap())).unwrap();
    }

    static BOOM: AtomicBool = AtomicBool::new(false);
    struct Boom;
    static BOOM_DETECTORS: [&dyn Detector; 1] = [&Boom];

    impl Detector for Boom {
        fn kind(&self) -> TensionKind {
            TensionKind::EditCollision
        }
        fn detect(
            &self,
            _cx: &DetectCx<'_>,
            _seeds: Option<&BTreeSet<BlockId>>,
            _out: &mut Vec<Found>,
        ) -> Result<(), rdy_engine::RdyError> {
            assert!(!BOOM.load(Ordering::SeqCst), "moves boom");
            Ok(())
        }
    }

    /// The log end of the closed project at `dir`, as text.
    fn log_end(dir: &Path) -> String {
        let r = Rdy::open(dir).unwrap();
        let end = format!("{:?}", r.store().log_end());
        r.close().unwrap();
        end
    }

    /// r68010: a reconcile after ready that moves nothing writes nothing to the log (no batch,
    /// no frame), whether it reuses the open-move tables or builds in full; it only replaces the
    /// record.
    #[test]
    fn r68010_a_reconcile_that_moves_nothing_writes_no_frame() {
        let (d, _) = fixture();
        let dir = d.path();
        let before = log_end(dir);
        let rep = reconcile(dir, |_| {});
        assert_eq!(rep.path, FirstBatchPath::Reused);
        assert!(rep.logged.is_empty(), "{:?}", rep.logged);
        assert_eq!(
            log_end(dir),
            before,
            "a reconcile that reused wrote to the log"
        );
        // the empty file a daemon's start leaves
        set_record_bytes_for_tests(dir, Some(b"")).unwrap();
        let rep = reconcile(dir, |_| {});
        assert_eq!(rep.path, FirstBatchPath::Full("no_record"));
        assert!(rep.logged.is_empty(), "{:?}", rep.logged);
        assert_eq!(log_end(dir), before, "a full reconcile wrote to the log");
        assert!(
            record_bytes_for_tests(dir).is_some(),
            "the record was replaced"
        );
    }

    /// r68010: the reconcile after ready reuses the open-move tables (nothing to detect) only
    /// when the record holds; a pack, build or detector change, another process's write, a
    /// missing or damaged record, a failed transition, a crash before the record was replaced
    /// or an incomplete history reconciles in full. Each logs what the full reconcile gives,
    /// causes (reopened) and re-key pairs included.
    #[test]
    fn r68010_daemon_reconcile_equals_full() {
        let (d, refunds) = fixture();
        let dir = d.path();

        // a valid record: the reconcile logs nothing, and detects nothing
        let rep = reconcile(dir, |_| {});
        assert_eq!(rep.path, FirstBatchPath::Reused);
        assert!(rep.logged.is_empty(), "{:?}", rep.logged);

        // a pack change while no rdy ran: the reconcile re-keys the collision
        std::fs::write(
            dir.join(".rdy/packs/soft.yaml"),
            "name: soft\nversion: \"1\"\nextends: rdy-standard\ntensions:\n  edit_collision: advisory\n",
        )
        .unwrap();
        std::fs::write(dir.join(".rdy.yaml"), "pack: soft\n").unwrap();
        let rep = reconcile(dir, |_| {});
        assert_eq!(rep.path, FirstBatchPath::Full("pack"));
        assert!(
            rep.logged
                .opened
                .iter()
                .any(|m| m.why.cause == Cause::Reopened && m.rekey.is_some()),
            "{:?}",
            rep.logged
        );
        // the reconcile kept the record: the next one reuses
        assert_eq!(reconcile(dir, |_| {}).path, FirstBatchPath::Reused);

        // a build change
        json_record(dir, |v| {
            v.insert("build".into(), json!("another build"));
        });
        assert_eq!(reconcile(dir, |_| {}).path, FirstBatchPath::Full("build"));

        // other detectors
        let fewer: &'static [&'static dyn Detector] = &DETECTORS[1..];
        // (all but edit collision: the reconcile resolves the collision)
        let rep = reconcile(dir, |r| r.set_detectors_for_tests(fewer));
        assert_eq!(rep.path, FirstBatchPath::Full("detectors"));
        assert!(!rep.logged.resolved.is_empty(), "{:?}", rep.logged);
        // that batch kept no record
        assert_eq!(reconcile(dir, |_| {}).path, FirstBatchPath::Full("end"));

        // another process's write, by a build with other detectors that keeps no record
        let mut other = Rdy::open(dir).unwrap();
        other.set_detectors_for_tests(fewer);
        upd(
            &mut other,
            "y",
            &refunds,
            "Refunds take a week, by y elsewhere.",
        );
        other.close().unwrap();
        assert_eq!(reconcile(dir, |_| {}).path, FirstBatchPath::Full("end"));

        // a missing record, a damaged one, one with an unknown key
        set_record_bytes_for_tests(dir, None).unwrap();
        assert_eq!(
            reconcile(dir, |_| {}).path,
            FirstBatchPath::Full("no_record")
        );
        set_record_bytes_for_tests(dir, Some(b"not json")).unwrap();
        assert_eq!(
            reconcile(dir, |_| {}).path,
            FirstBatchPath::Full("no_record")
        );
        json_record(dir, |v| {
            v.insert("extra".into(), json!(1));
        });
        assert_eq!(
            reconcile(dir, |_| {}).path,
            FirstBatchPath::Full("no_record")
        );

        // a transition that failed: the batch was sealed without its moves
        let mut r = Rdy::open(dir).unwrap();
        r.set_detectors_for_tests(&BOOM_DETECTORS);
        BOOM.store(true, Ordering::SeqCst);
        upd(&mut r, "x", &refunds, "Refunds take a week, by x, failed.");
        BOOM.store(false, Ordering::SeqCst);
        assert!(r.last_transition_error().is_some());
        r.close().unwrap();
        assert_eq!(reconcile(dir, |_| {}).path, FirstBatchPath::Full("end"));

        // a crash after the seal, before the record was replaced
        let kept = record_bytes_for_tests(dir).unwrap();
        let mut r = Rdy::open(dir).unwrap();
        upd(&mut r, "x", &refunds, "Refunds take a week, by x, crash.");
        r.close().unwrap();
        set_record_bytes_for_tests(dir, Some(&kept)).unwrap();
        assert_eq!(reconcile(dir, |_| {}).path, FirstBatchPath::Full("end"));

        // an incomplete history
        let rep = reconcile(dir, |r| partial_history_for_tests(r.root(), true));
        assert_eq!(rep.path, FirstBatchPath::Full("history"));
        partial_history_for_tests(dir, false);

        // and the record holds again
        assert_eq!(
            reconcile(dir, |r| partial_history_for_tests(r.root(), false)).path,
            FirstBatchPath::Reused
        );
    }
}

mod r6904 {
    //! The daemon's writer under the record's lifecycle: its record writes replace the
    //! bytes of the file a start made, in place, and make no name in `.rdy/run`.
    use rdy_daemon::Shared;
    use rdy_engine::transition_cache::{
        FirstBatchPath, first_batch_for_tests, record_bytes_for_tests, set_record_bytes_for_tests,
        watch_first_batch_for_tests,
    };
    use rdy_engine::{Rdy, Session, WriteRequest};
    use rdy_model::Role;
    use rdy_store::start_lock::StartGuard;
    use serde_json::{Value, json};
    use std::path::Path;

    /// The names in the project's `.rdy/run`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<String> = std::fs::read_dir(dir.join(".rdy/run"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        n.sort();
        n
    }

    /// Serves `dir`, runs the reconcile after ready and returns its path; it logged what the
    /// full reconcile gives.
    fn reconcile(dir: &Path) -> FirstBatchPath {
        let r = Rdy::open(dir).unwrap();
        let root = r.root().to_path_buf();
        watch_first_batch_for_tests(&root, true);
        let shared = Shared::new(r);
        shared.writer.reconcile_soon();
        // the writer serves in order: this read runs after the reconcile
        shared.writer.read(Box::new(|_| Ok(Value::Null))).unwrap();
        let rep = first_batch_for_tests(&root).expect("the reconcile's batch");
        shared.shutdown().unwrap();
        let (mut logged, mut full) = (rep.logged, rep.full.expect("the shadow reconcile"));
        (logged.at_ms, full.at_ms) = (0, 0);
        assert_eq!(logged, full, "{:?}", rep.path);
        rep.path
    }

    /// r6904: an empty or torn record (a write part way, a crash) reads as no record: the
    /// reconcile builds in full and then replaces the bytes of the same file, with no name made.
    #[test]
    fn r6904_partial_record_is_replaced_in_place() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let mut r = Rdy::init(dir, "rdy-standard").unwrap();
        r.write(
            &Session::human("human:w".into(), Role::Writer).unwrap(),
            WriteRequest {
                view: "w".into(),
                ops: serde_json::from_value(json!([
                    {"op": "create", "type": "doc", "fields": {"title": "T", "doc_type": "page"}}
                ]))
                .unwrap(),
                justification: None,
                message: String::new(),
            },
        )
        .unwrap();
        r.close().unwrap();
        // the run state a daemon's start leaves
        let start = StartGuard::try_take(&dir.join(".rdy")).unwrap().unwrap();
        start.make_record_file().unwrap();
        drop(start);
        let before = names(dir);
        assert_eq!(reconcile(dir), FirstBatchPath::Full("no_record"));
        let whole = record_bytes_for_tests(dir)
            .filter(|b| !b.is_empty())
            .expect("the reconcile replaced the record");
        let at = dir.join(".rdy/run/transition-baseline.json");
        let id = || rdy_store::fileid::FileId::lstat(&at).unwrap();
        let file = id();
        for len in [0, 1, whole.len() / 2, whole.len() - 1] {
            set_record_bytes_for_tests(dir, Some(&whole[..len])).unwrap();
            assert_eq!(
                reconcile(dir),
                FirstBatchPath::Full("no_record"),
                "{len} bytes"
            );
            assert_eq!(names(dir), before, "{len} bytes: a name was made");
            assert_eq!(
                record_bytes_for_tests(dir).as_ref(),
                Some(&whole),
                "{len} bytes"
            );
            assert_eq!(id(), file, "{len} bytes: the record is another file");
        }
        assert_eq!(reconcile(dir), FirstBatchPath::Reused);
        assert_eq!(names(dir), before);
    }
}

mod r69011 {
    //! The daemon's reconcile after ready publishes only what it changed: one that logs no move,
    //! fails nothing and recovers nothing stores no state and wakes no site worker; one that
    //! logs moves, fails or recovers publishes before its events are forwarded. Counts are the
    //! writer's publishes, read through its acknowledgement, which publishes nothing.
    use rdy_daemon::Shared;
    use rdy_engine::tensions::{DETECTORS, DetectCx, Detector, Found, TensionKind};
    use rdy_engine::transition_cache::{
        FirstBatchPath, first_batch_for_tests, watch_first_batch_for_tests,
    };
    use rdy_engine::{Event, Rdy, Scope, Session, WriteRequest};
    use rdy_model::{BlockId, Role};
    use rdy_store::transition::TransitionsV1;
    use serde_json::{Value, json};
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn writer(view: &str) -> Session {
        Session::human(format!("human:{view}"), Role::Writer).unwrap()
    }

    fn put(r: &mut Rdy, view: &str, ops: Value) -> rdy_engine::WriteResult {
        r.write(
            &writer(view),
            WriteRequest {
                view: view.into(),
                ops: serde_json::from_value(ops).unwrap(),
                justification: None,
                message: String::new(),
            },
        )
        .unwrap_or_else(|e| panic!("write to {view}: {e}"))
    }

    fn upd(r: &mut Rdy, view: &str, id: &BlockId, body: &str) {
        put(
            r,
            view,
            json!([{"op": "update", "id": id.to_string(), "body": body}]),
        );
    }

    /// A landed claim, `refunds`, with an open edit collision (views `x` and `y`), in the run
    /// state a daemon's start leaves, with a record that holds. Returns `refunds`.
    fn fixture() -> (tempfile::TempDir, BlockId) {
        let d = tempfile::tempdir().unwrap();
        let mut r = Rdy::init(d.path(), "rdy-standard").unwrap();
        std::fs::create_dir(d.path().join(".rdy/run")).unwrap();
        std::fs::write(d.path().join(".rdy/run/start.lock"), b"").unwrap();
        std::fs::write(d.path().join(".rdy/run/transition-baseline.json"), b"").unwrap();
        let w = put(
            &mut r,
            "base",
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
                {"op": "create", "type": "claim", "id": "$r", "parent": "$d", "body": "Refunds take a week."}
            ]),
        );
        let refunds = BlockId::parse(&w.created["$r"]).unwrap();
        let p = r
            .propose(&writer("base"), "base", "base", Some("test summary"))
            .unwrap();
        let approver = Session::human("human:founder".into(), Role::Approver).unwrap();
        r.land(&approver, &p.id).unwrap();
        upd(&mut r, "x", &refunds, "Refunds take a week, by x.");
        upd(&mut r, "y", &refunds, "Refunds take a week, by y.");
        r.close().unwrap();
        (d, refunds)
    }

    /// Serves the project at `dir` (after `before`), with no reconcile yet.
    fn serve(dir: &Path, before: impl FnOnce(&mut Rdy)) -> Arc<Shared> {
        let mut r = Rdy::open(dir).unwrap();
        before(&mut r);
        Shared::new(r)
    }

    /// The writer's publishes so far, read on the writer after every message sent before.
    fn publications(sh: &Shared) -> u64 {
        sh.writer.acknowledge().unwrap()
    }

    /// Runs the reconcile after ready and returns the publishes it made.
    fn reconcile(sh: &Shared) -> u64 {
        let before = publications(sh);
        sh.writer.reconcile_soon();
        publications(sh) - before
    }

    /// The open tensions of the published state: id, version key and severity of each.
    fn open_set(sh: &Shared) -> BTreeSet<String> {
        let set = sh.state.load().tensions().unwrap();
        set.iter()
            .map(|t| format!("{} {} {:?}", t.id, t.vkey, t.severity))
            .collect()
    }

    /// The open tensions of the closed project at `dir`, as a fresh open reads them.
    fn reopened_set(dir: &Path) -> (BTreeSet<String>, String) {
        let r = Rdy::open(dir).unwrap();
        let set = r
            .read()
            .tensions()
            .unwrap()
            .iter()
            .map(|t| format!("{} {} {:?}", t.id, t.vkey, t.severity))
            .collect();
        let end = format!("{:?}", r.store().log_end());
        r.close().unwrap();
        (set, end)
    }

    /// A detector that panics while `BOOM` is set, and finds nothing otherwise.
    static BOOM: AtomicBool = AtomicBool::new(false);
    struct Boom;

    impl Detector for Boom {
        fn kind(&self) -> TensionKind {
            TensionKind::EditCollision
        }
        fn detect(
            &self,
            _cx: &DetectCx<'_>,
            _seeds: Option<&BTreeSet<BlockId>>,
            _out: &mut Vec<Found>,
        ) -> Result<(), rdy_engine::RdyError> {
            assert!(!BOOM.load(Ordering::SeqCst), "moves boom");
            Ok(())
        }
    }

    /// rdy's own detectors and [`Boom`]: with `BOOM` unset they find what rdy's own find.
    fn boom_detectors() -> &'static [&'static dyn Detector] {
        static SET: std::sync::OnceLock<Vec<&'static dyn Detector>> = std::sync::OnceLock::new();
        SET.get_or_init(|| {
            let mut v: Vec<&'static dyn Detector> = DETECTORS.to_vec();
            v.push(&Boom);
            v
        })
    }

    /// r69011: a reconcile that logs no move, with a record that holds or none, publishes
    /// nothing; the writer then serves a later write, a read and the shutdown as before.
    #[test]
    fn r69011_unchanged_reconcile_keeps_writer_alive() {
        let (d, refunds) = fixture();
        let dir = d.path();
        for record in [None, Some(&b""[..])] {
            if let Some(bytes) = record {
                rdy_engine::transition_cache::set_record_bytes_for_tests(dir, Some(bytes)).unwrap();
            }
            let sh = serve(dir, |_| {});
            let root = sh.root.clone();
            watch_first_batch_for_tests(&root, false);
            assert_eq!(
                reconcile(&sh),
                0,
                "{record:?}: an unchanged reconcile publishes"
            );
            let rep = first_batch_for_tests(&root).expect("the reconcile's batch");
            assert!(rep.logged.is_empty(), "{record:?}: {:?}", rep.logged);
            let expected = match record {
                None => FirstBatchPath::Reused,
                Some(_) => FirstBatchPath::Full("no_record"),
            };
            assert_eq!(rep.path, expected);
            assert!(sh.writer.is_alive(), "{record:?}");
            // a later write runs, and its publish holds it
            let before = publications(&sh);
            let body = format!("Refunds take a week, by x, later ({record:?}).");
            let (wrote, id) = (body.clone(), refunds.clone());
            sh.writer
                .run(Box::new(move |r: &mut Rdy| {
                    upd(r, "x", &id, &wrote);
                    Ok(Value::Null)
                }))
                .unwrap();
            assert_eq!(publications(&sh), before + 1, "{record:?}");
            let m = sh
                .state
                .load()
                .materialized(&Scope::View("x".into()))
                .unwrap();
            assert_eq!(m.get(&refunds).unwrap().body, body, "{record:?}");
            // a read, then the shutdown
            let end = sh
                .writer
                .read(Box::new(|r: &Rdy| {
                    Ok(json!(format!("{:?}", r.store().log_end())))
                }))
                .unwrap();
            assert_eq!(end, json!(format!("{:?}", sh.state.load().seq())));
            sh.shutdown().unwrap();
            assert!(!sh.writer.is_alive(), "{record:?}");
        }
    }

    /// r69011: a reconcile that logs moves (a pack change while no rdy ran re-keys the
    /// collision) publishes once, and each of its batches is forwarded only after that publish:
    /// the forward sees the state that holds the batch. It logs what the full reconcile gives,
    /// and the published state reads what a fresh open of the store reads.
    #[test]
    fn r69011_moving_reconcile_publishes_before_events() {
        let (d, _) = fixture();
        let dir = d.path();
        std::fs::write(
            dir.join(".rdy/packs/soft.yaml"),
            "name: soft\nversion: \"1\"\nextends: rdy-standard\ntensions:\n  edit_collision: advisory\n",
        )
        .unwrap();
        std::fs::write(dir.join(".rdy.yaml"), "pack: soft\n").unwrap();
        let sh = serve(dir, |_| {});
        let root = sh.root.clone();
        watch_first_batch_for_tests(&root, true);
        // each forwarded batch: its events' seq, the published state's seq and the publishes,
        // as the forward meets them
        type Seen = Vec<(String, String, usize, u64)>;
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let (into, weak) = (Arc::clone(&seen), Arc::downgrade(&sh));
        sh.writer
            .set_before_forward(Some(Box::new(move |events: &[Arc<Event>], n: u64| {
                let sh = weak.upgrade().expect("the Shared");
                into.lock().unwrap().push((
                    format!("{:?}", events[0].seq),
                    format!("{:?}", sh.state.load().seq()),
                    events.len(),
                    n,
                ));
            })));
        let before = publications(&sh);
        assert_eq!(
            reconcile(&sh),
            1,
            "a reconcile that logs moves publishes once"
        );
        let rep = first_batch_for_tests(&root).expect("the reconcile's batch");
        assert_eq!(rep.path, FirstBatchPath::Full("pack"));
        let moves = rep.logged.opened.len()
            + rep.logged.resolved.len()
            + rep.logged.gone.len()
            + rep.logged.new.len();
        assert!(moves > 0, "{:?}", rep.logged);
        let plain = |rec: &TransitionsV1| {
            let mut rec = rec.clone();
            rec.at_ms = 0;
            rec
        };
        assert_eq!(
            plain(&rep.logged),
            plain(&rep.full.clone().expect("the shadow reconcile")),
            "the reconcile logs what the full reconcile gives"
        );
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "one batch: {seen:?}");
        let (events_seq, published_seq, events, n) = &seen[0];
        assert_eq!(
            events_seq, published_seq,
            "the forward reads the state that holds its batch"
        );
        assert_eq!(*n, before + 1, "the publish came before the forward");
        assert_eq!(*events, moves, "one event per move");
        let published = open_set(&sh);
        let at = format!("{:?}", sh.state.load().seq());
        assert_eq!(&at, events_seq);
        sh.writer.set_before_forward(None);
        sh.shutdown().unwrap();
        drop(sh);
        assert_eq!(
            reopened_set(dir),
            (published, at),
            "the published state reads what the store holds"
        );
    }

    /// r69011: a reconcile that logs no move still publishes what it changed or recovered: a
    /// failed transition (detectors that panic, so its moves were never computed), a transition
    /// error it clears, and a clean republish it retries after a panic. A pack change while no
    /// rdy ran that moves nothing reaches readers through the open's own publish, and the
    /// reconcile adds none.
    #[test]
    fn r69011_zero_moves_keeps_error_and_recovery_publication() {
        let (d, _) = fixture();
        let dir = d.path();
        let root_of = |sh: &Shared| sh.root.clone();

        // a detector failure: the batch is sealed without its moves, and the error stands
        let sh = serve(dir, |r| r.set_detectors_for_tests(boom_detectors()));
        let root = root_of(&sh);
        watch_first_batch_for_tests(&root, false);
        BOOM.store(true, Ordering::SeqCst);
        let published = reconcile(&sh);
        BOOM.store(false, Ordering::SeqCst);
        assert_eq!(published, 1, "a failed transition publishes");
        assert!(
            first_batch_for_tests(&root).is_none(),
            "no moves were computed"
        );
        let failed = sh
            .writer
            .run(Box::new(|r: &mut Rdy| {
                Ok(json!(r.last_transition_error().is_some()))
            }))
            .unwrap();
        assert_eq!(failed, json!(true), "the transition error stands");
        sh.shutdown().unwrap();
        drop(sh);

        // a transition error that the reconcile clears, with no move: a write's moves failed,
        // and the reconcile computes every move since open, which are none
        let sh = serve(dir, |r| r.set_detectors_for_tests(boom_detectors()));
        BOOM.store(true, Ordering::SeqCst);
        let wrote = sh.writer.run(Box::new(|r: &mut Rdy| {
            put(
                r,
                "z",
                json!([{"op": "create", "type": "doc", "fields": {"name": "z", "title": "Z", "doc_type": "page"}}]),
            );
            Ok(json!(r.last_transition_error().is_some()))
        }));
        BOOM.store(false, Ordering::SeqCst);
        assert_eq!(wrote.unwrap(), json!(true), "the write's moves failed");
        let root = root_of(&sh);
        watch_first_batch_for_tests(&root, false);
        assert_eq!(reconcile(&sh), 1, "a cleared transition error publishes");
        let rep = first_batch_for_tests(&root).expect("the reconcile's batch");
        assert!(rep.logged.is_empty(), "{:?}", rep.logged);
        let cleared = sh
            .writer
            .run(Box::new(|r: &mut Rdy| {
                Ok(json!(r.last_transition_error().is_none()))
            }))
            .unwrap();
        assert_eq!(cleared, json!(true));
        sh.shutdown().unwrap();
        drop(sh);

        // a clean republish that panicked after a write's panic: the reconcile retries it first
        let sh = serve(dir, |_| {});
        let out = sh.writer.run(Box::new(|r: &mut Rdy| {
            r.panic_full_publishes_for_tests(1);
            panic!("write test panic")
        }));
        assert!(out.is_err());
        let root = root_of(&sh);
        watch_first_batch_for_tests(&root, false);
        assert_eq!(reconcile(&sh), 1, "a recovered clean republish publishes");
        assert!(sh.writer.is_alive());
        sh.shutdown().unwrap();
        drop(sh);

        // a pack change that moves nothing: readers have it from the open
        std::fs::write(
            dir.join(".rdy/packs/quiet.yaml"),
            "name: quiet\nversion: \"1\"\nextends: rdy-standard\n",
        )
        .unwrap();
        std::fs::write(dir.join(".rdy.yaml"), "pack: quiet\n").unwrap();
        let sh = serve(dir, |_| {});
        let root = root_of(&sh);
        watch_first_batch_for_tests(&root, false);
        assert_eq!(reconcile(&sh), 0, "nothing changed at the reconcile");
        let rep = first_batch_for_tests(&root).expect("the reconcile's batch");
        assert_eq!(rep.path, FirstBatchPath::Full("pack"));
        assert!(rep.logged.is_empty(), "{:?}", rep.logged);
        assert_eq!(
            sh.state.load().pack().name,
            "quiet",
            "readers have the pack"
        );
        sh.shutdown().unwrap();
    }
}

fn r7001_status(engine: &dyn Engine, cwd: &std::path::Path) -> Value {
    let session = human();
    dispatch(
        &cx(engine, &session, cwd),
        "status",
        json!({"log_bytes": true}),
    )
    .unwrap()
}

fn r7001_doc(name: &str) -> impl FnOnce(&mut Rdy) -> Result<Value, RdyError> + Send + 'static {
    let name = name.to_string();
    move |r| {
        let ops = serde_json::from_value(json!([{"op": "create", "type": "doc", "id": "$d", "fields": {"name": name, "title": "D", "doc_type": "page"}}])).unwrap();
        r.write(
            &human(),
            WriteRequest {
                view: "work".into(),
                ops,
                justification: None,
                message: String::new(),
            },
        )?;
        Ok(json!({}))
    }
}

/// r7001: the status of a served project samples memory only at a settled checkpoint: after the
/// site worker has acknowledged the published generation, on the writer, at the sequence the
/// reply itself read. Two samples find the same roots and nothing cleared. A build without
/// `qa-memory-census` reports the two released memory numbers and nothing else.
#[test]
fn r7001_daemon_snapshot_is_settled_and_nonmutating() {
    let dir = tempfile::tempdir().unwrap();
    let shared = rdy_daemon::Shared::new(Rdy::init(dir.path(), "rdy-standard").unwrap());
    let engine = shared.engine();
    write_typed(engine.as_ref(), r7001_doc("one")).unwrap();
    // with no daemon identity there is no long-lived process to report on, in either build
    let unserved = r7001_status(engine.as_ref(), dir.path());
    assert_eq!(unserved.get("memory"), None, "{unserved}");
    shared.set_daemon_identity("0.0.0", rdy_daemon::BUILD);
    #[cfg(not(feature = "qa-memory-census"))]
    {
        let v = r7001_status(engine.as_ref(), dir.path());
        let memory: Vec<&String> = v["memory"].as_object().unwrap().keys().collect();
        assert_eq!(memory, ["capped_cache_bytes", "live_bytes"], "{v}");
    }
    #[cfg(feature = "qa-memory-census")]
    r7001_settled_checkpoints(&shared, &engine, dir.path());
    drop(engine);
    shared.shutdown().unwrap();
}

#[cfg(feature = "qa-memory-census")]
fn r7001_settled_checkpoints(
    shared: &std::sync::Arc<rdy_daemon::Shared>,
    engine: &std::sync::Arc<dyn Engine>,
    cwd: &std::path::Path,
) {
    use std::sync::mpsc::channel;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    // a bound on a hang, never what proves anything
    const HANG: Duration = Duration::from_secs(120);

    // the checkpoint of a reply: this process, this build, the reply's own sequence, settled
    let settled = |v: &Value| -> Value {
        let c = v["memory"]["census"].clone();
        assert_eq!(c["pid"], json!(std::process::id()), "{c}");
        assert_eq!(c["build"], json!(rdy_daemon::BUILD), "{c}");
        assert_eq!(c["seq"], v["seq"], "{c}");
        assert_eq!(c["settled"], json!(true), "{c}");
        assert_eq!(c["moved"], json!(false), "{c}");
        let at = &c["checkpoint"];
        assert_eq!(at["site_acked"], at["site_published"], "{c}");
        assert!(c["required_state_bytes"]["total"].as_u64().unwrap() > 0);
        assert!(c["owners"].as_array().unwrap().len() > 20, "{c}");
        // the residual is what the live reading holds beyond the measured bytes; the walk's own
        // scratch came after that reading, so it is no part of it. What may overlap or is only
        // estimated is listed apart: the floor is what stays unexplained if all of it held
        let bytes = |at: &Value| at.as_i64().unwrap_or_else(|| panic!("a count: {c}"));
        let measured = bytes(&c["unique_requested_bytes"]) - bytes(&c["modelled_bytes"]);
        let apart = &c["unreconciled"];
        let index = bytes(&c["counts"]["index_cache_bytes"]);
        assert!(index > 0, "{c}");
        assert_eq!(bytes(&apart["index_page_cache_bytes"]), index, "{c}");
        assert_eq!(
            bytes(&apart["walked_estimated_bytes"]),
            bytes(&c["modelled_bytes"]),
            "{c}"
        );
        assert_eq!(
            bytes(&apart["allocator_overhead_bytes"]),
            bytes(&c["allocator_overhead_bytes"]),
            "{c}"
        );
        assert_eq!(
            bytes(&apart["site_bytes"]),
            bytes(&c["site"]["total"]),
            "{c}"
        );
        let total: i64 = [
            "walked_estimated_bytes",
            "allocator_overhead_bytes",
            "index_page_cache_bytes",
            "site_bytes",
        ]
        .iter()
        .map(|key| bytes(&apart[*key]))
        .sum();
        assert_eq!(bytes(&apart["total"]), total, "{c}");
        // the closure proof's own cache figures: the index cache's count is never reconciled
        let caches = &c["capped_caches"];
        assert!(bytes(&caches["unreconciled_bytes"]) >= index, "{c}");
        assert!(
            bytes(&caches["reconciled_bytes"]) + bytes(&caches["unreconciled_bytes"])
                >= index + bytes(&c["counts"]["store_map_bytes"]),
            "{c}"
        );
        let live = v["memory"]["live_bytes"].as_i64();
        assert_eq!(
            c["residual_bytes"].as_i64(),
            live.map(|live| live - measured),
            "{c}"
        );
        assert_eq!(
            c["residual_floor_bytes"].as_i64(),
            live.map(|live| live - measured - total),
            "{c}"
        );
        // the site's own count is a row of its own, never bytes held alone
        let site = c["owners"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["owner"] == "site_builds")
            .unwrap_or_else(|| panic!("no site_builds row: {c}"));
        assert_eq!(site["unreconciled_bytes"], c["site"]["total"], "{site}");
        assert_eq!(site["exclusive_bytes"], 0, "{site}");
        // the reply the request built was let go before the live reading, and counted
        assert!(bytes(&c["reply"]["values"]) > 10, "{c}");
        assert!(bytes(&c["reply"]["string_bytes"]) > 0, "{c}");
        assert_eq!(
            c["reply"]["released_live_bytes"].is_u64(),
            live.is_some(),
            "{c}"
        );
        assert_eq!(
            c["request_start_live_bytes"].is_u64(),
            live.is_some(),
            "{c}"
        );
        c
    };
    let first = settled(&r7001_status(engine.as_ref(), cwd));
    let second = settled(&r7001_status(engine.as_ref(), cwd));
    assert_eq!(first["roots"], second["roots"], "a sample replaced a root");
    assert_eq!(
        first["required_state_bytes"],
        second["required_state_bytes"]
    );
    assert_eq!(second["counts"]["clear_calls"], json!(0), "{second}");
    assert_eq!(second["checkpoint"]["attempts"], json!(1), "{second}");

    // A reply grown by a buffer of its own, with the live reading replaced by the count of that
    // buffer's allocations: the buffer is alive when the report is built and gone at the live
    // reading, and what letting the reply go gave back is the request's own term.
    shared
        .site
        .census_live_reader(Some(Arc::new(|| Some(r7001_pad::live()))));
    let bytes = |c: &Value, key: &str| c["reply"][key].as_u64().unwrap();
    let plain = r7001_status(engine.as_ref(), cwd);
    let base = settled(&plain);
    assert_eq!(bytes(&base, "released_live_bytes"), 0, "{base}");
    shared.site.census_pad_reply(r7001_pad::BYTES);
    let v = r7001_status(engine.as_ref(), cwd);
    shared.site.census_pad_reply(0);
    shared.site.census_live_reader(None);
    let padded = v["memory"]["census"].clone();
    let pad = r7001_pad::BYTES as u64;
    assert_eq!(r7001_pad::made(), 1, "the report held the buffer");
    assert_eq!(v["memory"]["live_bytes"], json!(0), "{padded}");
    assert_eq!(padded["request_start_live_bytes"], json!(0), "{padded}");
    assert_eq!(bytes(&padded, "released_live_bytes"), pad, "{padded}");
    assert_eq!(bytes(&padded, "values"), bytes(&base, "values") + 1);
    assert!(
        bytes(&padded, "string_bytes") >= bytes(&base, "string_bytes") + pad,
        "{padded}"
    );
    assert!(
        v.get("census_pad").is_none(),
        "the answer is the report alone"
    );

    let sampler = || {
        let (engine, cwd) = (Arc::clone(engine), cwd.to_path_buf());
        std::thread::spawn(move || r7001_status(engine.as_ref(), &cwd))
    };

    // a site worker held before it acknowledges a publish: the sample waits for it
    let (holding_tx, holding) = channel();
    let (release_tx, release) = channel::<()>();
    let (holding_tx, release) = (Mutex::new(holding_tx), Mutex::new(release));
    shared.site.census_before_ack(Some(Arc::new(move || {
        let _ = holding_tx.lock().unwrap().send(());
        let _ = release.lock().unwrap().recv_timeout(HANG);
    })));
    write_typed(engine.as_ref(), r7001_doc("two")).unwrap();
    holding.recv_timeout(HANG).expect("the worker stepped");
    let (waiting_tx, waiting) = channel();
    shared.site.census_on_wait(Box::new(move || {
        let _ = waiting_tx.send(());
    }));
    let sample = sampler();
    waiting.recv_timeout(HANG).expect("the sample waits");
    assert!(!sample.is_finished(), "sampled past an unacknowledged site");
    shared.site.census_before_ack(None);
    release_tx.send(()).unwrap();
    let held = settled(&sample.join().unwrap());
    assert_ne!(held["seq"], second["seq"]);

    // a writer held across a sample, with a write that lands behind the reply's reads: the
    // checkpoint moved, so the whole reply is read again
    let (entered_tx, entered) = channel();
    let (go_tx, go) = channel::<()>();
    let writing = {
        let engine = Arc::clone(engine);
        std::thread::spawn(move || {
            write_typed(engine.as_ref(), move |r| {
                entered_tx.send(()).unwrap();
                let _ = go.recv_timeout(HANG);
                r7001_doc("three")(r)
            })
        })
    };
    entered.recv_timeout(HANG).expect("the write runs");
    let sample = sampler();
    // the sample has read the published state and waits for the writer
    let since = Instant::now();
    while shared.writer.queue_len() == 0 {
        assert!(
            since.elapsed() < HANG,
            "the sample never reached the writer"
        );
        std::thread::yield_now();
    }
    assert!(!sample.is_finished(), "sampled past a busy writer");
    go_tx.send(()).unwrap();
    writing.join().unwrap().unwrap();
    let moved = settled(&sample.join().unwrap());
    assert_eq!(moved["checkpoint"]["attempts"], json!(2), "{moved}");
    assert_ne!(moved["seq"], held["seq"]);
    assert_eq!(moved["counts"]["clear_calls"], json!(0));
}

/// QA only: counts the allocations of one size no other code asks for, so that a control sees
/// one buffer whatever the process's other tests allocate.
#[cfg(feature = "qa-memory-census")]
mod r7001_pad {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicU64, Ordering};

    pub const BYTES: usize = 8 * 1024 * 1024 + 4093;
    static LIVE: AtomicU64 = AtomicU64::new(0);
    static MADE: AtomicU64 = AtomicU64::new(0);

    pub fn live() -> u64 {
        LIVE.load(Ordering::SeqCst)
    }

    pub fn made() -> u64 {
        MADE.load(Ordering::SeqCst)
    }

    fn born(size: usize) {
        if size == BYTES {
            LIVE.fetch_add(BYTES as u64, Ordering::SeqCst);
            MADE.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn died(size: usize) {
        if size == BYTES {
            LIVE.fetch_sub(BYTES as u64, Ordering::SeqCst);
        }
    }

    pub struct Counting;

    // SAFETY: every call goes to `System` with the caller's arguments unchanged.
    #[allow(unsafe_code)]
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            born(layout.size());
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            born(layout.size());
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc_zeroed` requires.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            died(layout.size());
            // SAFETY: `ptr` came from `System` with `layout` (every allocation here is System's).
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            died(layout.size());
            born(new_size);
            // SAFETY: `ptr` came from `System` with `layout`; the caller's new size.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }
}

#[cfg(feature = "qa-memory-census")]
#[global_allocator]
static R7001_ALLOC: r7001_pad::Counting = r7001_pad::Counting;
