//! D-TXFHR: 0.70.0's public contract successor after W-core-11.
//!
//! The 0.68.0 fixture is frozen. A new warning code and the repin refusal's
//! corrected fix travel together as an explicit, additive successor.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const PREDECESSOR: &str = "rdy-0680-v1.json";
const PREDECESSOR_SHA: &str = "c9cc376db709c283a8ce5adb5bb16213134e34292f6df5c2941f0a032c2639e4";
const SUCCESSOR: &str = "rdy-0700-v1.json";
const SUCCESSOR_SHA: &str = "f2c019deb1d7b489c424db7b6d3372bed5072e454a92a4a301c64dec8191d78e";

fn contracts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/contracts")
}
fn read(name: &str) -> Value {
    serde_json::from_slice(&std::fs::read(contracts().join(name)).unwrap()).unwrap()
}

#[test]
fn r7001_predecessor_is_frozen_and_successor_selected() {
    let bytes = std::fs::read(contracts().join(PREDECESSOR)).unwrap();
    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), PREDECESSOR_SHA);
    let successor = std::fs::read(contracts().join(SUCCESSOR)).unwrap();
    assert_eq!(format!("{:x}", Sha256::digest(&successor)), SUCCESSOR_SHA);
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for selector in [
        "crates/rdy-qa/tests/release/release_contract.rs",
        "crates/rdy-qa/tests/cli/cli_rules.rs",
        "crates/rdy-cli/src/contract.rs",
    ] {
        let text = std::fs::read_to_string(root.join(selector)).unwrap();
        assert!(
            text.contains(&format!(
                "fixtures/contracts/{}\"",
                crate::release_ae3_contract::selected_by(selector)
            )),
            "{selector} selects the current successor"
        );
        assert!(
            !text.contains(&format!("fixtures/contracts/{PREDECESSOR}\"")),
            "{selector}"
        );
        assert!(
            !text.contains(&format!("fixtures/contracts/{SUCCESSOR}\"")),
            "{selector} must not select the frozen 0.70.0 fixture"
        );
    }
}

#[test]
fn r7002_repin_contract_delta_is_closed() {
    let was = read(PREDECESSOR);
    let now = read(SUCCESSOR);
    assert_eq!(
        was.as_object().unwrap().len(),
        now.as_object().unwrap().len()
    );
    assert_eq!(was["inventory_version"], now["inventory_version"]);
    let old = was["errors_warnings"].as_object().unwrap();
    let updated = now["errors_warnings"].as_object().unwrap();
    assert_eq!(old.len(), updated.len());
    for (key, value) in old {
        if key != "codes" && key != "error_rows" {
            assert_eq!(
                updated.get(key),
                Some(value),
                "other errors_warnings member {key}"
            );
        }
    }
    for (key, value) in was.as_object().unwrap() {
        if key != "errors_warnings" {
            assert_eq!(now.get(key), Some(value), "other contract row {key}");
        }
    }
    let before = old["codes"].as_object().unwrap();
    let after = updated["codes"].as_object().unwrap();
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(
        after.get("W_REPIN_NOOP"),
        Some(&Value::String("\"W_REPIN_NOOP\"".into()))
    );
    for (code, value) in before {
        assert_eq!(after.get(code), Some(value), "prior code {code}");
    }
    // No existing refusal row changes: W_REPIN_NOOP is additive; the CLI test
    // pins the revised no-op fix text that the contract inventory does not capture.
    assert_eq!(updated["error_rows"], old["error_rows"]);
}
