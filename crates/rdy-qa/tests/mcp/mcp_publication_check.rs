//! pub9 (D-0VCQ5, D-KDFZ3, D-KQ4CA): `rdy_publication_check` takes a strict request from any
//! session role, returns success for a blocked policy result, and carries no receipt or approval.
use rdy_engine::Rdy;
use rdy_mcp::tools::ERROR_ROWS;
use rdy_qa::fixtures::{approver, land, write};
use rdy_qa::mcp::McpClient;
use serde_json::{Value, json};

const DESCRIPTION: &str = "Check a publication profile's selected docs and references. Scope may be canon, a tag, a landing, a view or a proposal. Pass implicit:org for every doc. Against accepts canon, a tag or a landing with the same profile id and audience. Against_baseline takes the complete path of a baseline file from rdy_publication_baseline instead, for a previous publication of another project that shares this project's lineage; pass against or against_baseline, not both. Release is the candidate's product version: it checks shown content and decisions that ship in a later version, and against never supplies it. Inspect the aggregate status and relay warnings to the person. A blocked result is a successful read and authorizes nothing. This check does not authorize publication or find the last publication. The review names docs and decisions by title, counts the changes a reader sees and gives short excerpts. A first check lists the included docs.";

/// The tool's words before the review (pub9), and the words D-MCH70 adds to them (drv6).
const PUB9_DESCRIPTION: &str = "Check a publication profile's selected docs and references. Scope may be canon, a tag, a landing, a view or a proposal. Pass implicit:org for every doc. Against accepts canon, a tag or a landing with the same profile id and audience. Against_baseline takes the complete path of a baseline file from rdy_publication_baseline instead, for a previous publication of another project that shares this project's lineage; pass against or against_baseline, not both. Release is the candidate's product version: it checks shown content and decisions that ship in a later version, and against never supplies it. Inspect the aggregate status and relay warnings to the person. A blocked result is a successful read and authorizes nothing. This check does not authorize publication or find the last publication.";
const REVIEW_WORDS: &str = "The review names docs and decisions by title, counts the changes a reader sees and gives short excerpts. A first check lists the included docs.";

/// A public profile `open` that refers outside its selection, an org profile `site` over the same
/// doc, and a tag `v1.0.0`.
fn seed(dir: &std::path::Path) {
    let mut r = Rdy::open(dir).unwrap();
    let w = write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "doc", "id": "$a", "fields": {"name": "a", "title": "A", "doc_type": "page"}},
            {"op": "create", "type": "doc", "id": "$out", "fields": {"name": "out", "title": "Out", "doc_type": "page"}},
            {"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "admin", "title": "Admin", "doc_type": "page"}}
        ]),
    )
    .unwrap();
    let (a, out, admin) = (
        w.created["$a"].clone(),
        w.created["$out"].clone(),
        w.created["$admin"].clone(),
    );
    write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "prose", "parent": a, "body": format!("See {{{{{out}}}}}.")},
            {"op": "create", "type": "publication_profile", "parent": admin,
             "fields": {"key": "open", "title": "Open", "audience": "public", "select": [a]}},
            {"op": "create", "type": "publication_profile", "parent": admin,
             "fields": {"key": "site", "title": "Site", "audience": "org", "select": [a]}}
        ]),
    )
    .unwrap();
    land(&mut r, "work").unwrap();
    r.tag(&approver(), "v1.0.0", None, None).unwrap();
    r.close().unwrap();
}

/// The bytes of every log segment, by name: the log is the record, and a check adds nothing to it.
fn log_of(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir.join(".rdy/store/segments"))
        .unwrap()
        .flatten()
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    out.sort();
    assert!(!out.is_empty());
    out
}

/// Every object key in `v`, at any depth.
fn all_keys(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                out.push(k.clone());
                all_keys(x, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| all_keys(x, out)),
        _ => {}
    }
}

#[test]
fn pub9_check_inputs_are_strict_and_policy_is_not_authorization() {
    let d = tempfile::tempdir().unwrap();
    drop(Rdy::init(d.path(), "rdy-standard").unwrap());
    seed(d.path());
    let mut c = McpClient::start(d.path());

    // the tool and its description, exactly (in full help, D-6XAC2: the listing shows a caption)
    let tools = c.tools();
    let t = tools
        .iter()
        .find(|t| t["name"] == "rdy_publication_check")
        .expect("the tool is listed");
    assert_eq!(
        c.tool_help("rdy_publication_check")["description"],
        DESCRIPTION
    );
    let props: Vec<&str> = {
        let mut p: Vec<&str> = t["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        p.sort();
        p
    };
    assert_eq!(
        props,
        [
            "against",
            "against_baseline",
            "kungfu",
            "profile",
            "release",
            "scope"
        ]
    );
    assert_eq!(t["inputSchema"]["required"], json!(["profile"]));

    // a session is required
    let r = c.call("rdy_publication_check", json!({"profile": "site"}));
    assert_eq!(r.code(), Some("E_NO_SESSION"), "{r:?}");

    // one in-process server holds the store at a time
    drop(c);

    // every role the tool offers inspects: reader, writer, reviewer
    for (i, role) in ["reader", "writer", "reviewer"].into_iter().enumerate() {
        let mut m = McpClient::start(d.path());
        m.call(
            "rdy_session",
            json!({"actor": format!("agent:{role}"), "run": format!("r{i}"), "role": role}),
        )
        .ok();
        let before = log_of(d.path());
        let v = m
            .call("rdy_publication_check", json!({"profile": "site"}))
            .ok();
        assert_eq!(v["references"]["status"], "warning", "{role}: {v}");
        drop(m);
        assert_eq!(
            log_of(d.path()),
            before,
            "{role}: the check wrote to the log"
        );
    }

    let mut c = McpClient::start(d.path());
    c.call(
        "rdy_session",
        json!({"actor": "agent:a", "run": "r1", "role": "writer"}),
    )
    .ok();
    let log = log_of(d.path());
    // a misspelt key names the key it was close to
    let r = c.call(
        "rdy_publication_check",
        json!({"profile": "site", "againts": "canon"}),
    );
    assert_eq!(r.code(), Some("E_BAD_INPUT"), "{r:?}");
    assert!(format!("{r:?}").contains("against"), "{r:?}");
    let r = c.call("rdy_publication_check", json!({"scope": "canon"}));
    assert_eq!(r.code(), Some("E_BAD_INPUT"), "{r:?}");
    // a candidate may be an existing view (D-CWC91): bare and explicit are one report
    let in_view = c
        .call(
            "rdy_publication_check",
            json!({"profile": "site", "scope": "view:work"}),
        )
        .ok();
    assert_eq!(
        in_view["scope"],
        json!({"kind": "view", "landing": null, "view": "work"}),
        "{in_view}"
    );
    let bare = c
        .call(
            "rdy_publication_check",
            json!({"profile": "site", "scope": "work"}),
        )
        .ok();
    assert_eq!(bare, in_view);
    // the in-flight scope and an empty text are no candidate
    for bad in ["inflight", ""] {
        let r = c.call(
            "rdy_publication_check",
            json!({"profile": "site", "scope": bad}),
        );
        assert_eq!(r.code(), Some("E_BAD_INPUT"), "{bad}: {r:?}");
        assert!(
            format!("{r:?}").contains(
                "Publication check scope must be canon, tag:<name>, landing:<hash>, a view, or proposal:P-x@n."
            ),
            "{bad}: {r:?}"
        );
    }
    // a view name is case-sensitive: `Canon` names a view, and none exists
    let r = c.call(
        "rdy_publication_check",
        json!({"profile": "site", "scope": "Canon"}),
    );
    assert_eq!(r.code(), Some("E_NOT_FOUND"), "{r:?}");
    assert!(format!("{r:?}").contains(r#"no view \"Canon\""#), "{r:?}");
    // a baseline is canon, a tag or a landing: a view or a proposal is not
    for bad in ["work", "view:work", "inflight", "proposal:P-ABCDE@1"] {
        let r = c.call(
            "rdy_publication_check",
            json!({"profile": "site", "against": bad}),
        );
        assert_eq!(r.code(), Some("E_BAD_INPUT"), "{bad}: {r:?}");
        assert!(
            format!("{r:?}").contains(
                "Publication check against must be canon, tag:<name>, or landing:<hash>."
            ),
            "{bad}: {r:?}"
        );
    }
    let r = c.call(
        "rdy_publication_check",
        json!({"profile": "site", "scope": "tag:9.9.9"}),
    );
    assert_eq!(r.code(), Some("E_NOT_FOUND"), "{r:?}");
    let r = c.call("rdy_publication_check", json!({"profile": "nope"}));
    assert_eq!(r.code(), Some("E_NOT_FOUND"), "{r:?}");

    // a blocked policy is a result: no error, no warning, no receipt, no approval
    let v = c
        .call(
            "rdy_publication_check",
            json!({"profile": "open", "against": "tag:v1.0.0"}),
        )
        .ok();
    assert_eq!(v["references"]["status"], "blocked", "{v}");
    assert_eq!(v["warnings"], json!([]));
    let mut keys = vec![];
    all_keys(&v, &mut keys);
    for k in &keys {
        for word in ["receipt", "approv", "authoriz", "publish", "record", "card"] {
            // the review's `record_only` (D-BND1J) and its total `docs_record_only` (D-RDH1C) are
            // the only keys a word may stand in
            if word == "record" && (k == "record_only" || k == "docs_record_only") {
                continue;
            }
            assert!(!k.contains(word), "{k} in {v}");
        }
    }
    // an org policy warns with the engine's text
    let v = c
        .call("rdy_publication_check", json!({"profile": "site"}))
        .ok();
    assert_eq!(v["references"]["status"], "warning", "{v}");
    assert_eq!(v["warnings"][0]["code"], "W_PUBLICATION_REFERENCE");
    assert_eq!(
        v["warnings"][0]["fix"],
        "Review these references before you share the output."
    );

    drop(c);
    assert_eq!(
        log_of(d.path()),
        log,
        "no check, success or refusal, wrote to the log"
    );

    // the error catalogue: two rows, last, with the exact words
    let rows: Vec<&(&str, &str, &str)> = ERROR_ROWS.iter().rev().take(2).collect::<Vec<_>>();
    assert_eq!(
        *rows[1],
        (
            "E_PUBLICATION_REFERENCE",
            "a public profile refers to blocks outside its selection",
            "Include the target docs or remove these references. Run the publication check again."
        )
    );
    assert_eq!(
        *rows[0],
        (
            "W_PUBLICATION_REFERENCE",
            "an org profile has references outside its selection, or a live public profile has blocked references",
            "follow the warning's own fix"
        )
    );
}

/// A public profile `plan` over `guide`, which holds shown prose and one planned note, tagged
/// `v1.0.0`; a second landing plans one more note.
fn seed_planned(dir: &std::path::Path) {
    let mut r = Rdy::open(dir).unwrap();
    let w = write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "doc", "id": "$guide", "fields": {"name": "guide", "title": "Guide", "doc_type": "page"}},
            {"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "admin", "title": "Admin", "doc_type": "page"}}
        ]),
    )
    .unwrap();
    let (guide, admin) = (w.created["$guide"].clone(), w.created["$admin"].clone());
    write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "prose", "parent": guide, "body": "Shown words."},
            {"op": "create", "type": "note", "parent": guide, "body": "Planned.", "fields": {"planned": true}},
            {"op": "create", "type": "publication_profile", "parent": admin,
             "fields": {"key": "plan", "title": "Plan", "audience": "public", "select": [guide]}}
        ]),
    )
    .unwrap();
    land(&mut r, "work").unwrap();
    r.tag(&approver(), "v1.0.0", None, None).unwrap();
    write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "note", "parent": guide, "body": "Also planned.", "fields": {"planned": true}}
        ]),
    )
    .unwrap();
    land(&mut r, "work").unwrap();
    r.close().unwrap();
}

#[test]
fn relc4_the_tool_reports_hidden_planned_blocks_to_every_role() {
    let d = tempfile::tempdir().unwrap();
    drop(Rdy::init(d.path(), "rdy-standard").unwrap());
    seed_planned(d.path());
    for (i, role) in ["reader", "writer", "reviewer"].into_iter().enumerate() {
        let mut m = McpClient::start(d.path());
        m.call(
            "rdy_session",
            json!({"actor": format!("agent:{role}"), "run": format!("r{i}"), "role": role}),
        )
        .ok();
        let first = m
            .call("rdy_publication_check", json!({"profile": "plan"}))
            .ok();
        let list = &first["hidden_planned"];
        assert_eq!(
            (list["docs"].clone(), list["blocks"].clone()),
            (json!(1), json!(2)),
            "{role}"
        );
        assert_eq!(list["rows"][0]["title"], "Guide");
        assert_eq!(list["rows"][0]["doc_hidden"], false);
        assert_eq!(first["disclosure"], Value::Null);
        // no hidden text or id of a hidden block is in the report
        let text = first.to_string();
        assert!(
            !text.contains("Planned.") && !text.contains("Also planned."),
            "{text}"
        );
        let later = m
            .call(
                "rdy_publication_check",
                json!({"profile": "plan", "against": "tag:v1.0.0"}),
            )
            .ok();
        let new = &later["disclosure"]["newly_hidden_planned"];
        assert_eq!(
            (new["docs"].clone(), new["blocks"].clone()),
            (json!(1), json!(1)),
            "{role}"
        );
        assert_eq!(new["omitted_rows"], 0);
        // the closed input keys are unchanged
        let r = m.call(
            "rdy_publication_check",
            json!({"profile": "plan", "hidden_planned": true}),
        );
        assert_eq!(r.code(), Some("E_BAD_INPUT"), "{role}: {r:?}");
    }
}

/// drv6 (D-MCH70): the tool's description adds the review's words to the old ones, exactly, and
/// its input schema stays `profile`, `scope`, `against` and `release`.
#[test]
fn drv6_tool_description_names_the_readable_review() {
    assert_eq!(DESCRIPTION, format!("{PUB9_DESCRIPTION} {REVIEW_WORDS}"));
    let d = tempfile::tempdir().unwrap();
    drop(Rdy::init(d.path(), "rdy-standard").unwrap());
    let mut c = McpClient::start(d.path());
    let tools = c.tools();
    let t = tools
        .iter()
        .find(|t| t["name"] == "rdy_publication_check")
        .expect("the tool is listed");
    // the description is full help's (D-6XAC2: the listing shows a caption)
    let help = c.tool_help("rdy_publication_check");
    assert_eq!(help["description"], DESCRIPTION);
    assert!(
        help["description"]
            .as_str()
            .is_some_and(|s| s.ends_with(REVIEW_WORDS)),
        "{help}"
    );
    let mut props: Vec<&str> = t["inputSchema"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    props.sort();
    assert_eq!(
        props,
        [
            "against",
            "against_baseline",
            "kungfu",
            "profile",
            "release",
            "scope"
        ]
    );
    assert_eq!(t["inputSchema"]["required"], json!(["profile"]));
}
