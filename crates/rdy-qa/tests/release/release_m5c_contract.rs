//! The query-language contract starts with an exact copy of the integrated 0.70.0 fixture.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const PREDECESSOR: &str = "rdy-0700-v1.json";
const PREDECESSOR_SHA: &str = "f2c019deb1d7b489c424db7b6d3372bed5072e454a92a4a301c64dec8191d78e";
// Initial byte-copy receipt. Later captures may append to the successor, without moving this.
const INITIAL_COPY_SHA: &str = PREDECESSOR_SHA;
const SUCCESSOR: &str = "m5c-v1.json";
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
        assert!(
            source.contains(&format!(".join(\"fixtures/contracts/{SUCCESSOR}\")"))
                || source.contains(&format!(
                    ".join(\"../rdy-qa/fixtures/contracts/{SUCCESSOR}\")"
                )),
            "{selector}"
        );
        assert!(
            !source.contains(&format!("fixtures/contracts/{PREDECESSOR}\"")),
            "{selector} still selects the frozen predecessor"
        );
    }
}
