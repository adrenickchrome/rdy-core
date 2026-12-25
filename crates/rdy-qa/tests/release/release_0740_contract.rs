//! D-VYRZC, D-H67EN: the contract successor that says in the `E_UPSTREAM_REFUSED` row what rdy
//! shows for a hub code it does not know.
//!
//! The 0.72.0 fixture is frozen. The successor is a copy of it with that row's two words changed:
//! no command, flag, code or row is added, so `cli.tree` is the predecessor's.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

const PREDECESSOR: &str = "rdy-0720-v1.json";
const PREDECESSOR_SHA: &str = "19ce146a4238dcb479d9ff7084a07df77a4404797bb192d9f6f03f1de7737334";
pub(crate) const SUCCESSOR: &str = "rdy-0740-v1.json";
const FINAL_SHA: &str = "90a0b91cd7eed79dcf5c2a48a64e3f5f7f54be6a5a5e428327f35697912ed452";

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
fn r1298_the_successor_changes_only_the_refused_row() {
    let ((old_sha, old), (new_sha, new)) = (read(PREDECESSOR), read(SUCCESSOR));
    assert_eq!(old_sha, PREDECESSOR_SHA, "{PREDECESSOR} is frozen");
    let mut changes = Vec::new();
    crate::release_ae3_contract::diff("", &old, &new, &mut changes);
    assert_eq!(changes, ["changed /errors_warnings/error_rows"]);
    assert_eq!(new_sha, FINAL_SHA, "{SUCCESSOR} has its captured bytes");

    // the rows are one value to the walk: that one row differs, in its two words
    let rows = |v: &Value| {
        v["errors_warnings"]["error_rows"]
            .as_array()
            .unwrap()
            .clone()
    };
    let (was, now) = (rows(&old), rows(&new));
    assert_eq!(was.len(), now.len());
    let differing: Vec<&Value> = was
        .iter()
        .zip(&now)
        .filter(|(a, b)| a != b)
        .map(|(_, b)| b)
        .collect();
    assert_eq!(
        differing,
        [&json!([
            "E_UPSTREAM_REFUSED",
            "the hub refused the request; for a code rdy does not know, the message names the \
             hub's code and quotes the hub's message",
            "check the account's access on the hub before trying again; for a code rdy does not \
             know, the hub's fix"
        ])]
    );
}
