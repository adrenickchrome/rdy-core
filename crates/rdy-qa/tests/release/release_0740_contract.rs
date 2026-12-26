//! 0.74.0's public contract successor: the words of the `E_UPSTREAM_REFUSED` row (D-VYRZC,
//! D-H67EN), agent profiles (D-5HE10), `ruleset_required` and `kungfu` in the tool schemas.
//!
//! The 0.72.0 fixture is frozen. The successor adds no command, code or error row. The test takes
//! each change of this release out of the successor and finds the predecessor.
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

pub(crate) const PREDECESSOR: &str = "rdy-0720-v1.json";
const PREDECESSOR_SHA: &str = "19ce146a4238dcb479d9ff7084a07df77a4404797bb192d9f6f03f1de7737334";
pub(crate) const SUCCESSOR: &str = "rdy-0740-v1.json";
const FINAL_SHA: &str = "25ab797eb202c6f0645d7b8245dbb9ef3c9aac62ebe549b9e17ab0b1a9844d05";

fn read(name: &str) -> (String, Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/contracts")
        .join(name);
    let bytes = std::fs::read(path).unwrap();
    (
        format!("{:x}", Sha256::digest(&bytes)),
        serde_json::from_slice(&bytes).unwrap(),
    )
}

/// The object at the JSON pointer `at` of `v`.
fn object<'v>(v: &'v mut Value, at: &str) -> &'v mut Map<String, Value> {
    v.pointer_mut(at)
        .and_then(Value::as_object_mut)
        .unwrap_or_else(|| panic!("an object at {at}"))
}

/// Takes the member `key`, which this release added, out of the object at `at`.
fn take(v: &mut Value, at: &str, key: &str) -> Value {
    object(v, at)
        .remove(key)
        .unwrap_or_else(|| panic!("{at}/{key}"))
}

/// The value at `at` of `old`.
fn was<'v>(old: &'v Value, at: &str) -> &'v Value {
    old.pointer(at).unwrap_or_else(|| panic!("{at}"))
}

/// Puts the predecessor's value back at `at`, after checking the value this release gives.
fn back(rest: &mut Value, old: &Value, at: &str, now: Value) {
    let slot = rest.pointer_mut(at).unwrap_or_else(|| panic!("{at}"));
    assert_eq!(*slot, now, "{at}");
    *slot = was(old, at).clone();
}

#[test]
fn ap74_t7_the_contract_adds_only_this_release() {
    let ((old_sha, old), (new_sha, new)) = (read(PREDECESSOR), read(SUCCESSOR));
    assert_eq!(old_sha, PREDECESSOR_SHA, "{PREDECESSOR} is frozen");
    assert_eq!(new_sha, FINAL_SHA, "{SUCCESSOR} has its captured bytes");
    let mut rest = new.clone();

    // the corrected row, in its final words, and no other row
    let before = was(&old, "/errors_warnings/error_rows").as_array().unwrap();
    let rows = rest["errors_warnings"]["error_rows"]
        .as_array_mut()
        .unwrap();
    assert_eq!(rows.len(), before.len(), "no row was added");
    let at = rows
        .iter()
        .position(|r| r[0] == "E_UPSTREAM_REFUSED")
        .expect("the refused row");
    assert_eq!(
        rows[at],
        json!([
            "E_UPSTREAM_REFUSED",
            "the hub refused the request; for a code rdy does not know that comes with the hub's \
             words, the message names the hub's code and quotes the hub's message",
            "check the account's access on the hub before trying again; for a code rdy does not \
             know that comes with the hub's words, the hub's fix"
        ])
    );
    rows[at] = before[at].clone();

    // the selector fix lists `profile:<name>`, where it stands and where a refusal quotes it
    for at in [
        "/errors_warnings/templates/SELECTOR_FIX",
        "/schema_packs/instruction_selectors/refused/0/issues/0/2",
        "/schema_packs/instruction_selectors/refused/1/issues/0/2",
    ] {
        let now = was(&new, at).as_str().unwrap();
        let without = now.replace("command:<words>, or profile:<name>", "or command:<words>");
        assert_ne!(without, now, "{at}");
        assert_eq!(was(&old, at), &json!(without), "{at}");
        back(&mut rest, &old, at, json!(now));
    }

    // the `_meta` key, and the refusal that lists the keys
    let keys = rest["mcp"]["claim_meta"]["keys"].as_array_mut().unwrap();
    let count = keys.len();
    keys.retain(|k| k != "rdy/profile");
    assert_eq!(keys.len() + 1, count);
    let listed = "did you mean \"rdy/harness_session\"? the parameters here are rdy/actor, \
                  rdy/dedupe, rdy/harness_session, rdy/profile, rdy/role, rdy/run";
    let at = "/mcp/claim_meta/harness_session/misspelt/fix";
    back(&mut rest, &old, at, json!(listed));

    // the reply fields: the session's list, and whether a rule's ruleset is required
    let profile = take(&mut rest, "/mcp/result_fields/rdy_session/ok", "profile?");
    assert_eq!(profile, json!(["string"]));
    for form in ["add", "add person", "answer", "card", "edit", "remove"] {
        let at = format!("/mcp/result_fields/rdy_rule {form}/ok/rule");
        assert_eq!(take(&mut rest, &at, "ruleset_required"), "bool");
    }
    for form in [
        "add",
        "add card",
        "add person",
        "answer",
        "edit",
        "edit card",
        "remove",
    ] {
        let at = format!("/cli/runtime/probes/rule {form}/stdout/rule");
        assert_eq!(take(&mut rest, &at, "ruleset_required"), "bool");
    }

    // the changed help of `ruleset`: the old sentences stay, two follow
    let at = "/mcp/tools/rdy_rule/input_schema/properties/ruleset/description";
    let now = format!(
        "{} On add, a name that does not exist creates that ruleset, not required. The scope's \
         default name (My rules or Project rules) creates it required.",
        was(&old, at).as_str().unwrap()
    );
    back(&mut rest, &old, at, json!(now));
    // the `profile` parameter
    let parameters = "/mcp/tools/rdy_session/input_schema/properties";
    let profile = take(&mut rest, parameters, "profile");
    assert_eq!(profile["items"], json!({"type": "string"}));
    // `kungfu`: a string on every tool but the session's, a list on the instructions call
    let names: Vec<String> = object(&mut rest, "/mcp/tools").keys().cloned().collect();
    for name in names {
        let schema = format!("/mcp/tools/{name}/input_schema");
        let parameters = format!("{schema}/properties");
        if name == "rdy_session" {
            assert!(new.pointer(&format!("{parameters}/kungfu")).is_none());
            continue;
        }
        let kungfu = take(&mut rest, &parameters, "kungfu");
        let list = name == "rdy_instructions";
        assert_eq!(
            kungfu["type"],
            if list { "array" } else { "string" },
            "{name}"
        );
        // a tool that had no parameter had no `properties` either
        if old.pointer(&parameters).is_none() {
            assert_eq!(take(&mut rest, &schema, "properties"), json!({}), "{name}");
        }
    }

    // `rdy instructions --profile`, in its place and in the command's group
    let command = rest["cli"]["tree"]["subcommands"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|c| c["name"] == "instructions")
        .expect("the instructions command");
    let flag = command["args"].as_array_mut().unwrap().remove(1);
    assert_eq!(
        flag,
        json!({"action": "append", "id": "profile", "long": "profile", "num_args": "1",
               "value_names": ["NAME"]})
    );
    let members = command["groups"][0]["args"].as_array_mut().unwrap();
    assert_eq!(members.pop(), Some(json!("profile")));

    let mut changes = Vec::new();
    crate::release_ae3_contract::diff("", &old, &rest, &mut changes);
    assert_eq!(changes, Vec::<String>::new(), "nothing else moved");
}
