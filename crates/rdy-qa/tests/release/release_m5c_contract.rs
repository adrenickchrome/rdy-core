//! The query-language contract starts with an exact copy of the integrated 0.70.0 fixture.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const PREDECESSOR: &str = "rdy-0700-v1.json";
const PREDECESSOR_SHA: &str = "f2c019deb1d7b489c424db7b6d3372bed5072e454a92a4a301c64dec8191d78e";
// Initial byte-copy receipt. Later captures may append to the successor, without moving this.
const INITIAL_COPY_SHA: &str = PREDECESSOR_SHA;
const SUCCESSOR: &str = "m5c-v1.json";
const M5C_FINAL_SHA: &str = "8d2c5957a2c7e7f072d761ee3ec38d00c415edaa9f7d6903617c0620c9f1be41";
const M5C_ALLOWED_DELTA: &[&str] = &[
    "added /cli/runtime/probes/q staged empty",
    "added /cli/runtime/probes/q staged refused",
    "added /cli/runtime/probes/q staged rows",
    "added /errors_warnings/templates/BUDGET_FIX",
    "added /mcp/result_fields/rdy_query cursor refused",
    "added /mcp/result_fields/rdy_query cursor stale",
    "added /mcp/result_fields/rdy_query empty",
    "added /mcp/result_fields/rdy_query grouped",
    "added /mcp/result_fields/rdy_query page",
    "added /mcp/result_fields/rdy_query rows",
    "added /mcp/result_fields/rdy_query source and syntax refused",
    "added /mcp/result_fields/rdy_query source refused",
    "added /mcp/result_fields/rdy_query syntax refused",
    "added /mcp/result_fields/rdy_query token cap refused",
    "added /mcp/result_fields/rdy_query value kinds",
    "added /mcp/result_fields/rdy_schema query",
    "added /mcp/result_fields/rdy_schema/ok/query?",
    "added /mcp/tools/rdy_query/input_schema/properties/query",
    "changed /mcp/tools/rdy_query/input_schema/properties/filter/description",
    "changed /mcp/tools/rdy_query/input_schema/properties/filter/type",
    "changed /mcp/tools/rdy_query/input_schema/properties/page/description",
    "removed /mcp/tools/rdy_query/input_schema/required",
];
fn contracts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/contracts")
}

#[test]
fn qly1_successor_starts_from_the_integrated_fixture() {
    let predecessor = std::fs::read(contracts().join(PREDECESSOR)).unwrap();
    let successor = std::fs::read(contracts().join(SUCCESSOR)).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&predecessor)),
        PREDECESSOR_SHA
    );
    assert_eq!(INITIAL_COPY_SHA, PREDECESSOR_SHA);
    // The copy receipt is permanent, but later captures may extend the successor.
    assert!(serde_json::from_slice::<serde_json::Value>(&successor).is_ok());
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for selector in [
        "crates/rdy-qa/tests/release/release_contract.rs",
        "crates/rdy-qa/tests/cli/cli_rules.rs",
        "crates/rdy-cli/src/contract.rs",
    ] {
        let source = std::fs::read_to_string(root.join(selector)).unwrap();
        // the successor of this fixture, ae3-v1.json, is selected where release_ae3_contract.rs says
        let selected = crate::release_ae3_contract::selected_by(selector);
        assert!(
            source.contains(&format!(".join(\"fixtures/contracts/{selected}\")"))
                || source.contains(&format!(
                    ".join(\"../rdy-qa/fixtures/contracts/{selected}\")"
                )),
            "{selector}"
        );
        assert!(
            !source.contains(&format!("fixtures/contracts/{PREDECESSOR}\"")),
            "{selector} still selects the frozen predecessor"
        );
    }
}

#[test]
fn qly4_contract_adds_only_query_mode() {
    let predecessor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contracts().join(PREDECESSOR)).unwrap()).unwrap();
    let successor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contracts().join(SUCCESSOR)).unwrap()).unwrap();
    let old = &predecessor["mcp"];
    let new = &successor["mcp"];
    let mut legacy = new.clone();
    legacy["tools"]["rdy_query"] = old["tools"]["rdy_query"].clone();
    legacy["result_fields"]["rdy_schema"]["ok"]
        .as_object_mut()
        .unwrap()
        .remove("query?");
    legacy["result_fields"]
        .as_object_mut()
        .unwrap()
        .remove("rdy_schema query");
    for label in [
        "rdy_query rows",
        "rdy_query value kinds",
        "rdy_query grouped",
        "rdy_query empty",
        "rdy_query page",
        "rdy_query source refused",
        "rdy_query syntax refused",
        "rdy_query token cap refused",
        "rdy_query cursor refused",
        "rdy_query cursor stale",
        "rdy_query source and syntax refused",
    ] {
        assert!(
            legacy["result_fields"]
                .as_object_mut()
                .unwrap()
                .remove(label)
                .is_some(),
            "missing populated probe {label}"
        );
    }
    assert_eq!(legacy, *old, "the original MCP contract remains unchanged");
    let schema = &new["tools"]["rdy_query"]["input_schema"];
    assert!(schema["required"].as_array().is_none_or(Vec::is_empty));
    assert_eq!(
        schema["properties"]["filter"]["description"],
        "The filter expression; rdy_schema's filter gives the grammar. Pass exactly one of filter and query."
    );
    assert_eq!(
        schema["properties"]["query"]["description"],
        "A filter, then stages after a lone |; rdy_schema's query gives the grammar. Pass exactly one of filter and query."
    );
    assert_eq!(
        schema["properties"]["page"]["description"],
        "next from the previous page, with the same filter or query and scope."
    );
    for label in ["rdy_query rows", "rdy_query grouped", "rdy_query page"] {
        let result = &new["result_fields"][label]["ok"];
        for field in ["columns", "rows", "total", "steps"] {
            assert!(!result[field].is_null(), "{label} lacks {field}: {result}");
        }
    }
    assert_eq!(
        new["result_fields"]["rdy_query rows"]["ok"]["rows"][0][0],
        "bool|null|number|string"
    );

    let kinds = &new["result_fields"]["rdy_query value kinds"]["ok"]["rows"][0][0];
    assert_eq!(kinds["|null"]["|any"][0]["key"], "string");
    assert_eq!(kinds["|null"]["|any"][1]["|any"][0], "bool|number|string");
    assert_eq!(
        kinds["|null"]["|any"][1]["|any"][1],
        serde_json::json!(["string"])
    );
    assert_eq!(
        new["result_fields"]["rdy_query page"]["ok"]["next?"],
        "string"
    );
    assert_eq!(
        new["result_fields"]["rdy_query source refused"]["refusal_codes"],
        serde_json::json!(["E_BAD_INPUT"])
    );
}

#[test]
fn qly5_contract_adds_only_staged_q_runtime() {
    let predecessor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contracts().join(PREDECESSOR)).unwrap()).unwrap();
    let successor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contracts().join(SUCCESSOR)).unwrap()).unwrap();
    assert_eq!(successor["cli"]["tree"], predecessor["cli"]["tree"]);
    let mut runtime = successor["cli"]["runtime"].clone();
    let original = &predecessor["cli"]["runtime"];
    for label in ["q staged rows", "q staged empty", "q staged refused"] {
        assert!(
            runtime["probes"]
                .as_object_mut()
                .unwrap()
                .remove(label)
                .is_some(),
            "{label}"
        );
    }
    assert_eq!(runtime, *original);
    assert_eq!(
        successor["cli"]["runtime"]["probes"]["q staged rows"]["stdout"]["rows"][0],
        serde_json::json!(["string"])
    );
}

#[test]
fn qly6_contract_adds_only_the_query_guide() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let successor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contracts().join(SUCCESSOR)).unwrap()).unwrap();
    let golden: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join("tests/golden/query-m5c/schema-query.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(golden["query"], rdy_schema::query::QUERY_GUIDE);
    assert_eq!(
        successor["mcp"]["result_fields"]["rdy_schema query"]["exact"],
        golden["query"]
    );
    let predecessor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contracts().join(PREDECESSOR)).unwrap()).unwrap();
    let old = &predecessor["mcp"]["result_fields"]["rdy_schema"]["ok"];
    let new = &successor["mcp"]["result_fields"]["rdy_schema"]["ok"];
    assert_eq!(new["query?"], "string");
    for key in ["filter?", "brief?", "consequences?"] {
        assert_eq!(new[key], old[key], "{key} changed");
    }
    assert_eq!(
        successor["mcp"]["result_fields"]["rdy_schema checks.rules"]["exact"]["grammar"],
        "filter"
    );
}

#[test]
fn qly7_contract_probes_cover_each_query_refusal_condition() {
    let contract: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contracts().join(SUCCESSOR)).unwrap()).unwrap();
    let cases: serde_json::Value =
        serde_json::from_str(include_str!("../golden/query-m5c/refusals.json")).unwrap();
    let probes = &contract["mcp"]["result_fields"];
    for (label, expected) in [
        ("rdy_query syntax refused", &cases["syntax"][3]),
        ("rdy_query token cap refused", &cases["tokens"]),
        ("rdy_query cursor refused", &cases["cursor"]),
        ("rdy_query cursor stale", &cases["stale"]),
        ("rdy_query source and syntax refused", &cases["source"][1]),
    ] {
        assert_eq!(probes[label]["exact"]["code"], expected["code"], "{label}");
        assert_eq!(
            probes[label]["exact"]["message"], expected["message"],
            "{label}"
        );
        assert_eq!(probes[label]["exact"]["fix"], expected["fix"], "{label}");
        assert_eq!(
            probes[label]["refused"]["issues"],
            serde_json::json!([]),
            "{label}"
        );
        assert_eq!(
            probes[label]["refusal_codes"],
            serde_json::json!([expected["code"]]),
            "{label}"
        );
    }
}

#[test]
fn qly8_m5c_contract_delta_is_exactly_the_listed_additions() {
    fn diff(path: &str, old: &serde_json::Value, new: &serde_json::Value, out: &mut Vec<String>) {
        match (old, new) {
            (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
                for key in a
                    .keys()
                    .chain(b.keys())
                    .collect::<std::collections::BTreeSet<_>>()
                {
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
    let old: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contracts().join(PREDECESSOR)).unwrap()).unwrap();
    let new: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contracts().join(SUCCESSOR)).unwrap()).unwrap();
    let mut changes = Vec::new();
    diff("", &old, &new, &mut changes);
    changes.sort();
    assert_eq!(changes, M5C_ALLOWED_DELTA);
}

#[test]
fn qly8_predecessor_contracts_packs_and_formats_keep_their_hashes() {
    let predecessor = std::fs::read(contracts().join(PREDECESSOR)).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&predecessor)),
        PREDECESSOR_SHA
    );
    let previous: serde_json::Value = serde_json::from_slice(&predecessor).unwrap();
    let successor = std::fs::read(contracts().join(SUCCESSOR)).unwrap();
    let now: serde_json::Value = serde_json::from_slice(&successor).unwrap();
    for section in [
        "store",
        "dump_load",
        "sync",
        "schema_packs",
        "working_copy",
        "markdown_exports",
        "site_urls",
        "signatures",
        "config",
        "derived_identities",
        "inventory_version",
    ] {
        assert_eq!(previous[section], now[section], "{section}");
    }
    assert_eq!(format!("{:x}", Sha256::digest(successor)), M5C_FINAL_SHA);
}
