//! D-S033V, D-6XAC2, D-PJE1F: 0.72.0's public contract successor after the MCP cost cut.
//!
//! The M5c fixture is frozen. The successor starts as an exact copy of it; the capture that
//! follows changes only the paths that [`AE3_ALLOWED_DELTA`] lists, and [`AE3_FINAL_SHA`] pins
//! its bytes. No predecessor byte moves, and no check on the words of the guidance moves with
//! the capture.
//!
//! The cut adds no command, flag or error, so `cli.tree` is the predecessor's. `release_contract.rs`
//! selects the latest successor of this one (`release_0740_contract.rs`), because its capture is
//! the one that moved. The command tree is walked
//! by `rdy-cli`'s `contract` and the rule listing is read by `cli_rules`; both compare `cli.tree`
//! and keep naming the M5c fixture, whose tree this one holds byte for byte (`ae34`). A successor
//! that changes the tree moves them with it.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const PREDECESSOR: &str = "m5c-v1.json";
const PREDECESSOR_SHA: &str = "8d2c5957a2c7e7f072d761ee3ec38d00c415edaa9f7d6903617c0620c9f1be41";
// Initial byte-copy receipt. The capture that follows changes the successor, never this receipt.
const INITIAL_COPY_SHA: &str = PREDECESSOR_SHA;
pub(crate) const SUCCESSOR: &str = "ae3-v1.json";
const AE3_FINAL_SHA: &str = "b7e7330c1ba3b7e3224dd03e6cf806860c2aeb2712cc60324c2a263bb340039b";
/// Every path the capture changes, in sorted order. An added, changed or removed value is named
/// once, at the deepest object path that both fixtures share.
const AE3_ALLOWED_DELTA: &[&str] = &[
    "added /cli/runtime/probes/new doc/stdout/versions",
    "added /cli/runtime/probes/new folder/stdout/versions",
    "added /mcp/result_fields/rdy_decide/ok/versions",
    "added /mcp/result_fields/rdy_revoke/ok/versions",
    "added /mcp/result_fields/rdy_session/ok/overview",
    "added /mcp/result_fields/rdy_supersede/ok/versions",
    "added /mcp/result_fields/rdy_write/ok/versions",
    "added /mcp/tools/rdy_context/input_schema/properties/ids",
    "added /mcp/tools/rdy_context/input_schema/properties/max_tokens/description",
    "added /mcp/tools/rdy_context/input_schema/properties/path",
    "added /mcp/tools/rdy_overview/input_schema/properties/depth",
    "added /mcp/tools/rdy_overview/input_schema/properties/path",
    "added /working_copy/commit_replies/agent/versions",
    "added /working_copy/commit_replies/human/versions",
    "changed /mcp/tools/rdy_context/input_schema/properties/depth/description",
    "changed /mcp/tools/rdy_context/input_schema/properties/id/type",
    "changed /mcp/tools/rdy_search/input_schema/properties/max_tokens/description",
    "changed /mcp/tools/rdy_suspects/input_schema/properties/max_tokens/description",
    "removed /mcp/tools/rdy_context/input_schema/required",
];

/// The fixture that the selector in `file` (a path from the workspace root) names now.
pub(crate) fn selected_by(file: &str) -> &'static str {
    if file.ends_with("tests/release/release_contract.rs") {
        crate::release_0740_contract::SUCCESSOR
    } else {
        PREDECESSOR
    }
}

fn contracts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/contracts")
}

fn read(name: &str) -> Value {
    serde_json::from_slice(&std::fs::read(contracts().join(name)).unwrap()).unwrap()
}

fn sha(name: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(std::fs::read(contracts().join(name)).unwrap())
    )
}

/// The differing paths of two documents, as `added|changed|removed <path>`: objects are walked,
/// anything else (a leaf, an array) is one value.
pub(crate) fn diff(path: &str, old: &Value, new: &Value, out: &mut Vec<String>) {
    match (old, new) {
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                let here = format!("{path}/{key}");
                match (a.get(key), b.get(key)) {
                    (Some(x), Some(y)) => diff(&here, x, y, out),
                    (None, Some(_)) => out.push(format!("added {here}")),
                    (Some(_), None) => out.push(format!("removed {here}")),
                    _ => unreachable!(),
                }
            }
        }
        _ if old != new => out.push(format!("changed {path}")),
        _ => {}
    }
}

#[test]
fn ae31_successor_starts_from_the_byte_copy_of_the_m5c_fixture() {
    assert_eq!(sha(PREDECESSOR), PREDECESSOR_SHA, "{PREDECESSOR} is frozen");
    assert_eq!(INITIAL_COPY_SHA, PREDECESSOR_SHA);
    // the copy receipt is permanent; the capture that follows it extends the successor
    let (old, new) = (read(PREDECESSOR), read(SUCCESSOR));
    assert!(new.is_object());
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for selector in [
        "crates/rdy-qa/tests/release/release_contract.rs",
        "crates/rdy-qa/tests/cli/cli_rules.rs",
        "crates/rdy-cli/src/contract.rs",
    ] {
        let source = std::fs::read_to_string(root.join(selector)).unwrap();
        let selected = selected_by(selector);
        assert!(
            source.contains(&format!("fixtures/contracts/{selected}\"")),
            "{selector} selects {selected}"
        );
        // no selector names any other fixture of this lineage
        for other in [
            PREDECESSOR,
            SUCCESSOR,
            crate::release_0720_contract::SUCCESSOR,
            crate::release_0740_contract::SUCCESSOR,
        ] {
            if other != selected {
                assert!(
                    !source.contains(&format!("fixtures/contracts/{other}\"")),
                    "{selector} selects {selected} and not {other}"
                );
            }
        }
        // a selector that stays with the frozen fixture reads only the tree, and the tree is
        // the same in both
        if selected == PREDECESSOR {
            assert_eq!(new["cli"]["tree"], old["cli"]["tree"], "{selector}");
        }
    }
    assert_eq!(
        selected_by("crates/rdy-qa/tests/release/release_contract.rs"),
        crate::release_0740_contract::SUCCESSOR
    );
}

#[test]
fn ae32_contract_delta_is_exactly_the_listed_paths() {
    let mut sorted = AE3_ALLOWED_DELTA.to_vec();
    sorted.sort();
    sorted.dedup();
    assert_eq!(
        sorted, AE3_ALLOWED_DELTA,
        "the allowlist is sorted and has no repeat"
    );
    let (old, new) = (read(PREDECESSOR), read(SUCCESSOR));
    let mut changes = Vec::new();
    diff("", &old, &new, &mut changes);
    changes.sort();
    assert_eq!(changes, AE3_ALLOWED_DELTA);
}

#[test]
fn ae33_the_final_bytes_are_pinned_and_the_predecessor_keeps_its_own() {
    assert_eq!(
        sha(SUCCESSOR),
        AE3_FINAL_SHA,
        "{SUCCESSOR} has its captured bytes"
    );
    assert_eq!(sha(PREDECESSOR), PREDECESSOR_SHA, "{PREDECESSOR} is frozen");
    assert_ne!(
        AE3_FINAL_SHA, PREDECESSOR_SHA,
        "{SUCCESSOR} is a successor, not a copy"
    );
}

#[test]
fn ae34_no_other_row_or_member_moves() {
    let (old, new) = (read(PREDECESSOR), read(SUCCESSOR));
    let (Value::Object(was), Value::Object(now)) = (&old, &new) else {
        panic!("the fixtures are objects");
    };
    assert_eq!(
        was.keys().collect::<Vec<_>>(),
        now.keys().collect::<Vec<_>>(),
        "every row of {PREDECESSOR} is there"
    );
    for (row, value) in was {
        if !["cli", "mcp", "working_copy"].contains(&row.as_str()) {
            assert_eq!(&now[row], value, "row {row}");
        }
    }
    // the command line: the tree and every runtime fact but the two replies that list versions
    assert_eq!(new["cli"]["tree"], old["cli"]["tree"]);
    let mut cli = new["cli"].clone();
    for probe in ["new doc", "new folder"] {
        assert_eq!(
            cli["runtime"]["probes"][probe]["stdout"]["versions"],
            json!({"<id>": "string"}),
            "{probe}"
        );
        cli["runtime"]["probes"][probe]["stdout"]
            .as_object_mut()
            .unwrap()
            .remove("versions");
    }
    assert_eq!(cli, old["cli"]);
    // the working copy: the two commit replies list versions
    let mut working = new["working_copy"].clone();
    for who in ["agent", "human"] {
        assert_eq!(
            working["commit_replies"][who]["versions"],
            json!({"<id>": "string"}),
            "{who}"
        );
        working["commit_replies"][who]
            .as_object_mut()
            .unwrap()
            .remove("versions");
    }
    assert_eq!(working, old["working_copy"]);
    // the MCP row but its tools and result fields
    for (member, value) in old["mcp"].as_object().unwrap() {
        if !["tools", "result_fields"].contains(&member.as_str()) {
            assert_eq!(&new["mcp"][member], value, "mcp.{member}");
        }
    }
}

#[test]
fn ae35_mcp_changes_are_the_cost_cut_and_nothing_else() {
    let (old, new) = (read(PREDECESSOR), read(SUCCESSOR));
    let (old_tools, new_tools) = (&old["mcp"]["tools"], &new["mcp"]["tools"]);
    let touched = ["rdy_context", "rdy_overview", "rdy_search", "rdy_suspects"];
    assert_eq!(
        old_tools.as_object().unwrap().keys().collect::<Vec<_>>(),
        new_tools.as_object().unwrap().keys().collect::<Vec<_>>(),
        "no tool is added or dropped"
    );
    for (name, tool) in old_tools.as_object().unwrap() {
        if !touched.contains(&name.as_str()) {
            assert_eq!(&new_tools[name], tool, "{name}");
        }
    }
    // rdy_overview: two parameters more, and the tool's own words and schema otherwise as were
    let mut overview = new_tools["rdy_overview"].clone();
    let props = overview["input_schema"]["properties"]
        .as_object_mut()
        .unwrap();
    assert_eq!(
        props.remove("depth").unwrap(),
        json!({
            "description": "How many levels of the tree to return, 1 to 32 (default 2).",
            "format": "uint32", "minimum": 0, "type": ["integer", "null"]
        })
    );
    assert_eq!(
        props.remove("path").unwrap(),
        json!({
            "description": "Open the tree at a folder or doc: an id, key or path. A doc comes back alone.",
            "type": ["string", "null"]
        })
    );
    assert_eq!(overview, old_tools["rdy_overview"]);
    // rdy_context: `ids` and `path` beside `id`, which is no longer required
    let mut context = new_tools["rdy_context"].clone();
    let schema = context["input_schema"].as_object_mut().unwrap();
    assert!(
        schema.remove("required").is_none(),
        "no parameter is required"
    );
    assert_eq!(
        old_tools["rdy_context"]["input_schema"]["required"],
        json!(["id"])
    );
    let props = schema["properties"].as_object_mut().unwrap();
    assert_eq!(
        props.remove("ids").unwrap(),
        json!({
            "description": "Up to 100 block ids, keys or paths, each once in the order given. The reply is `blocks`: each block's context without its history, or `{id, error}` for one the scope does not hold.",
            "items": {"type": "string"}, "type": ["array", "null"]
        })
    );
    assert_eq!(
        props.remove("path").unwrap(),
        json!({
            "description": "A block, folder or doc: its blocks in tree order, itself first, as `blocks`.",
            "type": ["string", "null"]
        })
    );
    assert_eq!(
        props["depth"]["description"],
        "rdy_impact only: traversal depth (default 3). rdy_context accepts it and ignores it."
    );
    assert_eq!(props["id"]["type"], json!(["string", "null"]));
    assert_eq!(
        props["max_tokens"]["description"],
        "The budget of the reply, at most 100000 (default 1000). A cut of `ids` or `path` keeps whole blocks and says `truncated`, `omitted` and `omitted_ids`."
    );
    // restore what was: the rest of the tool is the predecessor's
    props["depth"]["description"] = json!("rdy_impact only: traversal depth (default 3).");
    props["id"]["type"] = json!("string");
    props["max_tokens"]
        .as_object_mut()
        .unwrap()
        .remove("description");
    context["input_schema"]["required"] = json!(["id"]);
    assert_eq!(context, old_tools["rdy_context"]);
    // the read default is 1,000 tokens (D-S033V): two budget sentences say so, and no other word
    for (tool, was, now) in [
        (
            "rdy_search",
            "The budget for this page of matches (default 4000).",
            "The budget for this page of matches (default 1000).",
        ),
        (
            "rdy_suspects",
            "The budget of the reply, at most 100000 (default 4000).",
            "The budget of the reply, at most 100000 (default 1000).",
        ),
    ] {
        assert_eq!(
            old_tools[tool]["input_schema"]["properties"]["max_tokens"]["description"],
            was
        );
        let mut tool_now = new_tools[tool].clone();
        assert_eq!(
            tool_now["input_schema"]["properties"]["max_tokens"]["description"],
            now
        );
        tool_now["input_schema"]["properties"]["max_tokens"]["description"] = json!(was);
        assert_eq!(tool_now, old_tools[tool], "{tool}");
    }
    // the results: the session carries the overview, and a write lists the versions it made
    let (old_rf, new_rf) = (&old["mcp"]["result_fields"], &new["mcp"]["result_fields"]);
    let mut session = new_rf["rdy_session"].clone();
    let overview = session["ok"]
        .as_object_mut()
        .unwrap()
        .remove("overview")
        .unwrap();
    assert_eq!(session, old_rf["rdy_session"]);
    for member in [
        "canon", "coverage", "pack", "project", "reminder", "session", "tree",
    ] {
        assert!(
            !overview[member].is_null(),
            "the session's overview has {member}"
        );
    }
    assert!(overview["tree"][0]["path"].is_string());
    let mut results = new_rf.clone();
    for tool in ["rdy_write", "rdy_decide", "rdy_supersede", "rdy_revoke"] {
        assert_eq!(
            results[tool]["ok"]["versions"],
            json!({"<id>": "string"}),
            "{tool}"
        );
        results[tool]["ok"]
            .as_object_mut()
            .unwrap()
            .remove("versions");
    }
    results["rdy_session"] = old_rf["rdy_session"].clone();
    assert_eq!(&results, old_rf);
}
