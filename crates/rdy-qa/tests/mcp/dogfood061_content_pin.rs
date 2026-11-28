//! r619 (D-FP6Y1): `rdy_read` and `rdy show` read the same stored block by its content pin
//! `<id>@<content hash>`: the block alone, in every read format, with no current descendants or
//! graph facts; the pin takes no scope, and `--blame` refuses it.
use rdy_engine::{Rdy, Scope};
use rdy_model::BlockId;
use rdy_qa::fixtures::{human_env, land, project, write};
use rdy_qa::mcp::*;
use serde_json::{Value, json};

fn rdy(dir: &std::path::Path, args: &[&str]) -> (bool, String, String) {
    // direct mode: no test leaves a detached daemon behind
    let (_cfg, env) = human_env("human:qa");
    let out = rdy_qa::fixtures::rdy_command()
        .arg("--no-daemon")
        .args(args)
        .current_dir(dir)
        .env("RDY_ACTOR", "human:qa")
        .envs(env)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into(),
        String::from_utf8_lossy(&out.stderr).into(),
    )
}

fn tool_err(c: &mut McpClient, args: Value) -> Value {
    match c.call("rdy_read", args) {
        Reply::ToolError(v) => v,
        other => panic!("expected a tool error, got {other:?}"),
    }
}

/// The content hash a pin of `id` records in canon.
fn canon_pin(r: &Rdy, id: &str) -> String {
    let st = r.read();
    st.block(&Scope::Canon, &BlockId::parse(id).unwrap())
        .unwrap()
        .content_hash_with(st.reader().tracking())
        .to_string()
}

#[test]
fn r619_mcp_read_and_cli_show_return_the_same_pinned_block() {
    let (dir, mut r) = project();
    let w = write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "ledgers", "title": "Ledgers", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "Ledgers settle at noon. Then they close."}
        ]),
    )
    .unwrap();
    land(&mut r, "work").unwrap();
    let (doc, section, claim) = (
        w.created["$d"].clone(),
        w.created["$s"].clone(),
        w.created["$c"].clone(),
    );
    let old = canon_pin(&r, &claim);
    let doc_hash = canon_pin(&r, &doc);
    // canon moves on: the claim says something else
    write(
        &mut r,
        "work",
        json!([{"op": "update", "id": claim, "body": "Ledgers settle at midnight."}]),
    )
    .unwrap();
    land(&mut r, "work").unwrap();
    drop(r);
    let pin = format!("{claim}@{}", &old[..12]);

    let mut c = McpClient::start(dir.path());
    c.call(
        "rdy_session",
        json!({"actor": "agent:qa", "role": "reader"}),
    )
    .ok();
    let read = |c: &mut McpClient, args: Value| c.call("rdy_read", args).ok();
    // every format reads the stored version, alone
    let compact = read(&mut c, json!({"id": pin}));
    assert_eq!(compact["format"], "compact");
    assert_eq!(
        compact["text"],
        format!("{claim} claim: Ledgers settle at noon."),
        "{compact}"
    );
    let markdown = read(&mut c, json!({"id": pin, "format": "markdown"}));
    let md = markdown["text"].as_str().unwrap();
    assert!(
        md.contains("Ledgers settle at noon. Then they close."),
        "{md}"
    );
    assert!(!md.contains("midnight"), "{md}");
    let yaml = read(&mut c, json!({"id": pin, "format": "yaml"}));
    let yaml_text = yaml["text"].as_str().unwrap();
    assert!(
        yaml_text.contains("Ledgers settle at noon. Then they close."),
        "{yaml_text}"
    );
    assert!(!yaml_text.contains("---"), "one block: {yaml_text}");
    for v in [&compact, &markdown, &yaml] {
        assert_eq!(v["id"], claim.as_str());
        assert!(
            v.get("as_built").is_none() && v.get("conflict").is_none(),
            "{v}"
        );
        assert!(v.get("next").is_none(), "{v}");
    }
    // a pinned doc reads without its current children
    let d = read(&mut c, json!({"id": format!("{doc}@{}", &doc_hash[..16])}));
    assert_eq!(d["text"], format!("{doc} doc: Ledgers"), "{d}");
    let d = read(
        &mut c,
        json!({"id": format!("{doc}@{doc_hash}"), "format": "markdown"}),
    );
    assert_eq!(d["text"], format!("# Ledgers {{#{doc}}}"), "{d}");
    assert!(!d.to_string().contains(&section));
    // a pattern keeps or drops the one block
    let kept = read(&mut c, json!({"id": pin, "pattern": "Then they close"}));
    assert_eq!(kept["matched"], 1, "{kept}");
    assert!(kept["text"].as_str().unwrap().contains("noon"), "{kept}");
    let none = read(&mut c, json!({"id": pin, "pattern": "/mid.ight/"}));
    assert_eq!(
        (&none["matched"], &none["text"]),
        (&json!(0), &json!("")),
        "{none}"
    );
    // the pin takes no scope, canon included
    let e = tool_err(&mut c, json!({"id": pin, "scope": "canon"}));
    assert_eq!(e["code"], "E_BAD_INPUT");
    assert_eq!(
        e["message"],
        format!(
            "{claim}@{} reads pinned content and cannot take scope",
            &old[..12]
        )
    );
    assert_eq!(
        e["fix"],
        format!("drop the scope; {claim}@<content hash> reads a pinned version")
    );
    drop(c);

    // rdy show gives the same stored block, as JSON and as text
    let (ok, out, err) = rdy(dir.path(), &["show", &pin, "--json"]);
    assert!(ok, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["id"], claim.as_str());
    assert_eq!(v["block_type"], "claim");
    assert_eq!(v["parent"], section.as_str());
    assert_eq!(v["body"], "Ledgers settle at noon. Then they close.");
    assert!(yaml_text.contains(v["body"].as_str().unwrap()));
    assert_eq!(v["content_hash"], old.as_str());
    assert_eq!(v["pinned"], true);
    for k in [
        "children",
        "outgoing",
        "incoming",
        "governing",
        "suspects",
        "history",
    ] {
        assert_eq!(v[k], json!([]), "{k}: {v}");
    }
    for k in ["doc", "status", "status_words", "justification"] {
        assert_eq!(v[k], Value::Null, "{k}: {v}");
    }
    assert_eq!(v["history_more"], false);
    let (ok, text, err) = rdy(dir.path(), &["show", &pin]);
    assert!(ok, "{err}");
    assert!(
        text.contains("Ledgers settle at noon. Then they close."),
        "{text}"
    );
    assert!(
        text.trim_end().ends_with(&format!("pinned content: {old}")),
        "{text}"
    );
    assert!(!text.contains("midnight"), "{text}");
    // --blame has no scoped block to blame
    let (ok, _, err) = rdy(dir.path(), &["show", &pin, "--blame"]);
    assert!(!ok);
    assert!(err.contains("E_BAD_INPUT"), "{err}");
    assert!(
        err.contains("blame needs a scoped block, not a content-hash pin"),
        "{err}"
    );
    assert!(
        err.contains("drop --blame to read the pinned content"),
        "{err}"
    );
}
