//! The contract successor for the recapture of the hub's sync wire fixture v2.
//!
//! The 0.74.0 fixture is frozen. The successor is a copy of it with one digest changed. ok14
//! compares it with the live files.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

const PREDECESSOR: &str = "rdy-0740-v1.json";
const PREDECESSOR_SHA: &str = "25ab797eb202c6f0645d7b8245dbb9ef3c9aac62ebe549b9e17ab0b1a9844d05";
pub(crate) const SUCCESSOR: &str = "rdy-0750-v1.json";
const FINAL_SHA: &str = "13400a712dae84b7f8b73a35b5362f39fdd83b5804315c22b1cf6078b818e0f4";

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

#[test]
fn r1559_the_successor_changes_only_the_wire_v2_digest() {
    let ((old_sha, old), (new_sha, new)) = (read(PREDECESSOR), read(SUCCESSOR));
    assert_eq!(old_sha, PREDECESSOR_SHA, "{PREDECESSOR} is frozen");
    let mut changes = Vec::new();
    crate::release_ae3_contract::diff("", &old, &new, &mut changes);
    assert_eq!(
        changes,
        ["changed /sync/fixture_digests/sync-client-wire-v2.json"]
    );
    assert_eq!(new_sha, FINAL_SHA, "{SUCCESSOR} has its captured bytes");
}
