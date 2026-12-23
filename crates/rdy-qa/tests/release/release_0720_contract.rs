//! D-1JVRB, D-6XAC2: 0.72.0's public contract successor for the `markdown` op of `rdy_write`.
//!
//! The AE3 fixture is frozen. The successor starts as an exact copy of it; the capture that
//! follows changes only the paths that [`ALLOWED_DELTA`] lists, and [`FINAL_SHA`] pins its
//! bytes. The op adds no command, flag or error, so `cli.tree` is the predecessor's, and the
//! selectors of the command tree stay where `release_ae3_contract.rs` puts them.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

const PREDECESSOR: &str = "ae3-v1.json";
const PREDECESSOR_SHA: &str = "b7e7330c1ba3b7e3224dd03e6cf806860c2aeb2712cc60324c2a263bb340039b";
pub(crate) const SUCCESSOR: &str = "rdy-0720-v1.json";
const FINAL_SHA: &str = "19ce146a4238dcb479d9ff7084a07df77a4404797bb192d9f6f03f1de7737334";
/// Every path the capture changes, in sorted order: the op (its name in `rdy_schema`'s reply and
/// its row in the `ops` description) and the write reply's field.
const ALLOWED_DELTA: &[&str] = &[
    "added /mcp/result_fields/rdy_schema/ok/ops?/markdown",
    "added /mcp/result_fields/rdy_write/ok/markdown?",
    "changed /mcp/tools/rdy_write/input_schema/properties/ops/description",
];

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
fn mdw6_the_successor_adds_only_the_markdown_op() {
    let ((old_sha, old), (new_sha, new)) = (read(PREDECESSOR), read(SUCCESSOR));
    assert_eq!(old_sha, PREDECESSOR_SHA, "{PREDECESSOR} is frozen");
    let mut changes = Vec::new();
    crate::release_ae3_contract::diff("", &old, &new, &mut changes);
    changes.sort();
    assert_eq!(changes, ALLOWED_DELTA);
    assert_eq!(new_sha, FINAL_SHA, "{SUCCESSOR} has its captured bytes");

    // the op: one more row in the `ops` description, and every other word as it was
    let ops = "/mcp/tools/rdy_write/input_schema/properties/ops/description";
    let text = |v: &Value| v.pointer(ops).and_then(Value::as_str).unwrap().to_string();
    let (was, now) = (text(&old), text(&new));
    let start = now
        .find(r#"{"op":"markdown""#)
        .expect("the markdown op is described");
    let end = now[start..].find('\n').map_or(now.len(), |n| start + n + 1);
    let mut without = now.clone();
    without.replace_range(start..end, "");
    assert_eq!(without.trim_end(), was.trim_end(), "{now}");

    // the reply: the field a `markdown` write adds, absent on every other write
    assert_eq!(
        new["mcp"]["result_fields"]["rdy_write"]["ok"]["markdown?"],
        json!({
            "creates": [{"id": "string", "type": "string"}],
            "deletes": ["string"],
            "doc": "string",
            "moves": ["string"],
            "unmapped": [{"kind": "string", "line": "number"}],
            "updates": ["string"],
        })
    );
}
