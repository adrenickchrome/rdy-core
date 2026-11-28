//! r619 (D-FP6Y1): `rdy show <id>@<content hash>` prints the stored block alone and its whole
//! content hash; an exact tag name keeps its read; the grammar's refusals are exact.
use rdy_engine::Scope;
use rdy_model::BlockId;
use rdy_qa::fixtures::{approver, human_env, land, project, write};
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

/// The refusal of `rdy show <args>`: its stderr, which names the code, message and fix.
fn refused(dir: &std::path::Path, args: &[&str], code: &str, message: &str, fix: &str) {
    let (ok, out, err) = rdy(dir, args);
    assert!(!ok, "{args:?}: {out}");
    for part in [code, message, fix] {
        assert!(err.contains(part), "{args:?}: {part:?} in {err}");
    }
}

#[test]
fn r619_cli_show_prints_pinned_content_and_exact_refusals() {
    let (dir, mut r) = project();
    let w = write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "ledgers", "title": "Ledgers", "doc_type": "page"}},
            {"op": "create", "type": "requirement", "id": "$q", "parent": "$d", "fields": {"priority": "must"}, "body": "Ledgers are atomic when settled."}
        ]),
    )
    .unwrap();
    land(&mut r, "work").unwrap();
    r.tag(&approver(), "v1.0.0", None, None).unwrap();
    let q = w.created["$q"].clone();
    let st = r.read();
    let old = st
        .block(&Scope::Canon, &BlockId::parse(&q).unwrap())
        .unwrap()
        .content_hash_with(st.reader().tracking())
        .to_string();
    drop(st);
    write(
        &mut r,
        "work",
        json!([{"op": "update", "id": q, "fields": {"priority": "should"}, "body": "Ledgers are atomic always."}]),
    )
    .unwrap();
    land(&mut r, "work").unwrap();
    drop(r);
    let pin = format!("{q}@{}", old[..20].to_ascii_uppercase());

    // the text: header, the stored fields and body, then the whole content hash
    let (ok, text, err) = rdy(dir.path(), &["show", &pin]);
    assert!(ok, "{err}");
    assert!(
        text.starts_with(&format!("{q} requirement (version ")),
        "{text}"
    );
    assert!(text.contains("\"priority\": \"must\""), "{text}");
    assert!(text.contains("Ledgers are atomic when settled."), "{text}");
    assert!(
        !text.contains("always") && !text.contains("should"),
        "{text}"
    );
    assert!(
        text.trim_end().ends_with(&format!("pinned content: {old}")),
        "{text}"
    );
    // the JSON: the stored block and no graph or history
    let (ok, out, err) = rdy(dir.path(), &["show", &pin, "--json"]);
    assert!(ok, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["fields"], json!({"priority": "must"}));
    assert_eq!(
        (&v["pinned"], &v["content_hash"]),
        (&json!(true), &json!(old))
    );
    assert_eq!(
        (&v["history"], &v["history_more"]),
        (&json!([]), &json!(false))
    );
    // an exact tag name keeps its read
    let (ok, out, err) = rdy(dir.path(), &["show", &format!("{q}@v1.0.0"), "--json"]);
    assert!(ok, "{err}");
    assert!(out.contains("when settled"), "{out}");
    assert!(!out.contains("\"pinned\""), "{out}");
    // the refusals
    let prefix = old[..20].to_string();
    refused(
        dir.path(),
        &["show", &pin, "--scope", "canon"],
        "E_BAD_INPUT",
        &format!("{q}@{prefix} reads pinned content and cannot take scope"),
        &format!("drop the scope; {q}@<content hash> reads a pinned version"),
    );
    refused(
        dir.path(),
        &["show", &pin, "--blame"],
        "E_BAD_INPUT",
        "blame needs a scoped block, not a content-hash pin",
        "drop --blame to read the pinned content",
    );
    refused(
        dir.path(),
        &["show", &format!("{q}@{}", &old[..11])],
        "E_BAD_INPUT",
        "a content hash needs 12 to 64 hex digits",
        "give a tag name or a content hash of 12 to 64 hex digits",
    );
    refused(
        dir.path(),
        &["show", &format!("ledgers@{prefix}")],
        "E_BAD_INPUT",
        "a content-hash read needs a local block id",
        "use <id>@<content hash> with a local block id",
    );
    refused(
        dir.path(),
        &["show", &format!("{q}@000000000000")],
        "E_NOT_FOUND",
        &format!("no stored content of {q} matches 000000000000"),
        "check the block id and content hash",
    );
}
