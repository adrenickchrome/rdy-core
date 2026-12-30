//! r6302 (D-TXFHR, D-E30RA, D-6XAC2): the contract fixture of release 0.63.0.
//!
//! `rdy-0630-v1.json` was the current fixture until its successor `rdy-0640-v1.json` (itself
//! succeeded by `rdy-0650-v1.json`, `rdy-0660-v1.json`, `rdy-0670-v1.json` and `rdy-0680-v1.json`). It started
//! as a byte copy of `rdy-0610-v1.json`, the fixture release 0.61.0 shipped with, which is
//! frozen from here on, and every selector named it until its successor. The tests here keep every earlier fixture as it was, pin the leaf delta
//! from the predecessor to the tasks of this release, and pin that nothing vanishes: no
//! parameter type, required set, error code or result member of the predecessor is removed.
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The predecessor of this release's fixture: the fixture of 0.61.0, frozen from here on.
const PREDECESSOR: &str = "rdy-0610-v1.json";

/// The sha256 of [`PREDECESSOR`], the bytes 0.61.0 shipped. It never moves: a later contract
/// change is a successor fixture, never an edit of that file.
const PREDECESSOR_SHA: &str = "0d8e7c8b0d314269964cb313bed88d80a82f37e20e5f46219e26a9779cf2f1ea";

/// This release's fixture, which every selector named until its successor [`SUCCESSOR`].
const SELECTED: &str = "rdy-0630-v1.json";

/// The successor of [`SELECTED`] that 0.64.0 shipped with. It only feeds the selector
/// and folder-inventory checks: [`SELECTED`], [`PREDECESSOR`] and [`RELEASE_DELTA`] keep pinning
/// the 0.61.0 to 0.63.0 step.
const SUCCESSOR: &str = "rdy-0640-v1.json";

/// The successor of [`SUCCESSOR`] that 0.65.0 shipped with: every selector named it until its own
/// successor [`AFTER_NEXT`].
const NEXT: &str = "rdy-0650-v1.json";

/// The successor of [`NEXT`] that 0.66.0 shipped with: every selector named it until its own
/// successor [`AFTER_THAT`].
const AFTER_NEXT: &str = "rdy-0660-v1.json";

/// The successor of [`AFTER_NEXT`] that 0.67.0 shipped with: every selector named it until its
/// own successor [`LATEST`].
const AFTER_THAT: &str = "rdy-0670-v1.json";

/// The latest successor, which every selector names now.
const LATEST: &str = "m5c-v1.json";

/// The source file of each current-fixture selector, from the workspace root.
const SELECTORS: [&str; 3] = [
    "crates/rdy-qa/tests/release/release_contract.rs",
    "crates/rdy-cli/src/contract.rs",
    "crates/rdy-qa/tests/cli/cli_rules.rs",
];

/// The fixtures that a selector named before this release's fixture. No selector names one now.
/// (`release-1.json` is no earlier selection: the released baseline stays a named source.)
const PREVIOUSLY_SELECTED: [&str; 11] = [
    "repo-links-v1.json",
    "readme-from-rdy-v1.json",
    "disclosure-review-v1.json",
    "sync-client-v1.json",
    "sync-client-b-v1.json",
    "m5b-v1.json",
    "hub-forks-v1.json",
    "hub-ports-v1.json",
    "m5a-v1.json",
    "rdy-0590-v1.json",
    "rdy-0610-v1.json",
];

/// Every frozen contract fixture, with the sha256 of its bytes.
const FROZEN: &[(&str, &str)] = &[
    (
        "release-1.json",
        "635f63e24cb0a743892f52944b9b5182f4f013ca75f5491d9e05c120400a6ef6",
    ),
    (
        "repo-links-v1.json",
        "b975e0cad885386f134d9dbfab08bf7677ccdbbc9bdeb0c927289e9346f4ca27",
    ),
    (
        "mcp-http-v1.json",
        "13a8de668dedbbbd2591a6da4e24d65d7897de8368107ff90e9d89917e26a3de",
    ),
    (
        "m4a-v1.json",
        "49ca6b3f9cab4e97445c1de5df5a513fe97ceee3971d9ae17853307bc9922a71",
    ),
    (
        "m4bc-v1.json",
        "f8a229b41fff5337d52d8b614670a5b0edcbee534598b35c001064fa040d06c6",
    ),
    (
        "readme-from-rdy-v1.json",
        "883debf0ad6ba99e983662a92ddb8c7f044306cea027ca835994b39b5187dc16",
    ),
    (
        "disclosure-review-v1.json",
        "956044b4b5e6a51a9810f31a4c0c16ad81aa9a035d735ed4d8b9d7a1d9edf139",
    ),
    (
        "sd1-v1.json",
        "012ff9ed50f654618517e629e3dcfa6c8e28935bf311c880de2faaa40576aea2",
    ),
    (
        "sync-client-v1.json",
        "a8bc2d43a01a728f14d7926cb7ace8fd82d4312047f0c03f39720018efcae10c",
    ),
    (
        "sync-client-b-v1.json",
        "e65653b123aea1307a9e2ab9728f3b5d18e25b33b8f7ca8aa9fb2ff5a2dcb3e1",
    ),
    (
        "m5b-v1.json",
        "d00807ccc5ed37448eb81fec8addd240633596f73aa288b1dc54d26256d2fb41",
    ),
    (
        "hub-forks-v1.json",
        "5cff7aee1f5afb3e1e1e0364fc72fb7367a6acf103b1ad64040818cc13cd3252",
    ),
    (
        "hub-ports-v1.json",
        "1ca4ac7975b5518125d3ff65dc119f7e3d46e8305fc018a5425752d22f51fcab",
    ),
    (
        "m5a-v1.json",
        "b18e1992465210f6af99eabafb0290fb9b12f2288db5d5ac83bfa4f1a44bc4ec",
    ),
    (
        "rdy-0590-v1.json",
        "ed6911a05fe9a48491a9273a14f5fe2bb4c18d53aa2125493e731448ea4472cb",
    ),
    (PREDECESSOR, PREDECESSOR_SHA),
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn contracts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/contracts")
}

fn bytes(name: &str) -> Vec<u8> {
    let path = contracts().join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn read(name: &str) -> Value {
    serde_json::from_slice(&bytes(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// A list of identified entries as an object keyed by identity (`key=`, `name=`, `id=` or the
/// first string of a row), so a change reads as the entry's own path. Other lists stay lists.
fn keyed(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), keyed(x))).collect()),
        Value::Array(a) => {
            let identity = |e: &Value| -> Option<String> {
                for k in ["key", "name", "id"] {
                    if let Some(s) = e.get(k).and_then(Value::as_str) {
                        return Some(format!("{k}={s}"));
                    }
                }
                e.as_array()?.first()?.as_str().map(|s| format!("row={s}"))
            };
            let ids: Option<Vec<String>> = a.iter().map(identity).collect();
            match ids {
                Some(ids)
                    if !a.is_empty() && ids.iter().collect::<BTreeSet<_>>().len() == ids.len() =>
                {
                    let mut m = Map::new();
                    for (id, e) in ids.into_iter().zip(a) {
                        m.insert(id, keyed(e));
                    }
                    Value::Object(m)
                }
                _ => Value::Array(a.iter().map(keyed).collect()),
            }
        }
        other => other.clone(),
    }
}

/// Every member where `now` differs from `was`, keyed by its path, as `added|removed|changed`
/// with the member's value in `now` (null for a removal).
fn leaves(was: &Value, now: &Value, path: &str, out: &mut BTreeMap<String, (String, Value)>) {
    match (was, now) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for k in keys {
                let at = format!("{path}/{k}");
                match (a.get(k), b.get(k)) {
                    (None, Some(y)) => {
                        out.insert(at, ("added".into(), y.clone()));
                    }
                    (Some(_), None) => {
                        out.insert(at, ("removed".into(), Value::Null));
                    }
                    (Some(x), Some(y)) => leaves(x, y, &at, out),
                    (None, None) => unreachable!("the key is in one of the objects"),
                }
            }
        }
        _ if was != now => {
            out.insert(path.to_string(), ("changed".into(), now.clone()));
        }
        _ => {}
    }
}

/// The keyed delta from fixture `was` to fixture `now`.
fn delta(was: &str, now: &str) -> BTreeMap<String, (String, Value)> {
    let mut out = BTreeMap::new();
    leaves(&keyed(&read(was)), &keyed(&read(now)), "", &mut out);
    out
}

/// The leaves of this release's delta from [`PREDECESSOR`], each owned by an integrated task of
/// the release:
/// - compact tool discovery and full help: the `describe` flag of `rdy mcp` (and its place in
///   the flag group), and the optional `tool` parameter of `rdy_schema`. The tool rows read each
///   input schema from full help, so the compact listing moves no other row.
/// - session-bound ruleset values: the message and fix of the refusal when the private secret
///   cannot be read (`SECRET_MESSAGE`, `SECRET_FIX`), and the fix of the warning when an
///   instructions reply delivers a ruleset again without its current value (`RELOAD_FIX`).
///
/// - fixed tool sets: the `tools` flag of `rdy mcp`, the `mcp_tools` flag of `rdy setup` (with
///   their places in the flag groups), and the `mcp.tools` config key with its default row in
///   the config listings.
///
/// - selector coverage (stage 1): the message of a coverage warning and the fix of its count row
///   (`COVERAGE_MESSAGE`, `COVERAGE_MORE_FIX`). Each stored assessment's card now holds the
///   `Instruction coverage` fact, and the proposal version binds that record, so the seeded
///   scenario's proposal, landing and tension ids moved: the agent inbox lines, the logged
///   tensions and the two tension keys that replace the predecessor's. The two replaced keys are
///   the only removals, and [`RELEASE_REPLACED`] names each with the key that replaces it. The
///   propose reply, of the CLI and of rdy_propose, carries that fact as its assessment stores it
///   (`instruction_coverage`).
///
/// A later task of the release that moves a contract surface adds its own leaves here, with the
/// capture that writes them.
const RELEASE_DELTA: [&str; 28] = [
    "added /cli/tree/subcommands/name=mcp/args/id=describe",
    "added /cli/tree/subcommands/name=mcp/args/id=tools",
    "added /cli/tree/subcommands/name=setup/args/id=mcp_tools",
    "added /cli/runtime/probes/propose/stdout/instruction_coverage",
    "added /config/keys/key=mcp.tools",
    "added /config/listing/configured/json/key=mcp.tools",
    "added /config/listing/configured/json_show_origin/key=mcp.tools",
    "added /config/listing/defaults/json/key=mcp.tools",
    "added /config/listing/defaults/json_show_origin/key=mcp.tools",
    "added /derived_identities/scenario/tensions/tn-e643016220fd",
    "added /derived_identities/scenario/tensions/tn-e7e272e443af",
    "added /errors_warnings/templates/COVERAGE_MESSAGE",
    "added /errors_warnings/templates/COVERAGE_MORE_FIX",
    "added /errors_warnings/templates/RELOAD_FIX",
    "added /errors_warnings/templates/SECRET_FIX",
    "added /errors_warnings/templates/SECRET_MESSAGE",
    "added /mcp/result_fields/rdy_propose/ok/instruction_coverage",
    "added /mcp/tools/rdy_schema/input_schema/properties/tool",
    "changed /cli/tree/subcommands/name=mcp/groups/id=McpArgs/args",
    "changed /cli/tree/subcommands/name=setup/groups/id=SetupArgs/args",
    "changed /config/listing/configured/text",
    "changed /config/listing/configured/text_show_origin",
    "changed /config/listing/defaults/text",
    "changed /config/listing/defaults/text_show_origin",
    "changed /derived_identities/scenario/inboxes/agent:a/a",
    "changed /derived_identities/scenario/logged_tensions",
    "removed /derived_identities/scenario/tensions/tn-b9e76046fd54",
    "removed /derived_identities/scenario/tensions/tn-faacbc876888",
];

/// The derived identities this release replaces, each as (predecessor path, successor path).
/// The `Instruction coverage` fact moves the seeded scenario's landing id, so the two
/// edit-collision tensions that name the landing get new ids. The pairs follow the fixtures'
/// `tension_opened` lines: in each fixture the first replaces 4c8116c45adb on change
/// 37579917da30. This closed list is the only exception to "nothing vanishes".
const RELEASE_REPLACED: [(&str, &str); 2] = [
    (
        "/derived_identities/scenario/tensions/tn-b9e76046fd54",
        "/derived_identities/scenario/tensions/tn-e7e272e443af",
    ),
    (
        "/derived_identities/scenario/tensions/tn-faacbc876888",
        "/derived_identities/scenario/tensions/tn-e643016220fd",
    ),
];

/// The value at a `/`-separated path of a keyed fixture, if it is there.
fn at<'v>(v: &'v Value, path: &str) -> Option<&'v Value> {
    path.split('/')
        .skip(1)
        .try_fold(v, |v, k| v.as_object()?.get(k))
}

/// r6302: every selector names this release's fixture and no earlier one, every earlier fixture
/// keeps its bytes, and the folder holds those and this release's fixture and no other.
#[test]
fn r6302_successor_keeps_every_frozen_fixture() {
    for file in SELECTORS {
        let text =
            std::fs::read_to_string(root().join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert!(
            text.contains(&format!(
                "fixtures/contracts/{}\"",
                crate::release_ae3_contract::selected_by(file)
            )),
            "{file} selects the current fixture"
        );
        for former in [SELECTED, SUCCESSOR, NEXT, AFTER_NEXT, AFTER_THAT] {
            assert!(
                !text.contains(&format!("contracts/{former}\"")),
                "{file} no longer selects {former}"
            );
        }
        for earlier in PREVIOUSLY_SELECTED {
            assert!(
                !text.contains(&format!("contracts/{earlier}\"")),
                "{file} no longer selects {earlier}"
            );
        }
    }
    for (name, want) in FROZEN {
        assert_eq!(&sha(&bytes(name)), want, "{name} is frozen");
    }
    assert_eq!(
        FROZEN.last().copied(),
        Some((PREDECESSOR, PREDECESSOR_SHA)),
        "the predecessor is the last frozen fixture"
    );
    assert_ne!(
        sha(&bytes(SELECTED)),
        PREDECESSOR_SHA,
        "{SELECTED} is a successor"
    );
    let mut names: Vec<String> = std::fs::read_dir(contracts())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut want: Vec<&str> = FROZEN
        .iter()
        .map(|(n, _)| *n)
        .chain([SELECTED, SUCCESSOR, NEXT, AFTER_NEXT, AFTER_THAT, LATEST])
        .chain(["rdy-0680-v1.json"])
        .chain(["rdy-0700-v1.json"])
        .chain(["ae3-v1.json"])
        .chain(["rdy-0720-v1.json"])
        .chain(["rdy-0740-v1.json"])
        .chain(["rdy-0750-v1.json"])
        .collect();
    want.sort();
    assert_eq!(
        names, want,
        "the folder holds every frozen fixture, {SELECTED}, {SUCCESSOR}, {NEXT}, {AFTER_NEXT}, \
         {AFTER_THAT} and {LATEST}"
    );
}

/// r6302: the leaf delta from [`PREDECESSOR`] is exactly the closed set [`RELEASE_DELTA`], each
/// leaf traced to an integrated task of this release, and nothing of the predecessor vanishes:
/// no leaf is removed, and every top-level row of the predecessor is there, in order.
#[test]
fn r6302_successor_delta_names_its_tasks() {
    let mut ours: Vec<String> = delta(PREDECESSOR, SELECTED)
        .into_iter()
        .map(|(path, (kind, _))| format!("{kind} {path}"))
        .collect();
    ours.sort();
    let vanished: Vec<&str> = ours
        .iter()
        .filter_map(|l| l.strip_prefix("removed "))
        .collect();
    let replaced: Vec<&str> = RELEASE_REPLACED.iter().map(|(old, _)| *old).collect();
    assert_eq!(
        vanished, replaced,
        "nothing vanishes but the replaced derived identities"
    );
    let (was, now) = (keyed(&read(PREDECESSOR)), keyed(&read(SELECTED)));
    for (old, new) in RELEASE_REPLACED {
        let before = at(&was, old).unwrap_or_else(|| panic!("{PREDECESSOR} holds {old}"));
        let after = at(&now, new).unwrap_or_else(|| panic!("{SELECTED} holds {new}"));
        assert!(at(&now, old).is_none(), "{SELECTED} no longer holds {old}");
        assert_eq!(before, after, "{new} keeps the value of {old}");
        assert_eq!(after, "open", "{new} is open");
    }
    let mut want: Vec<String> = RELEASE_DELTA.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(
        ours, want,
        "the delta from {PREDECESSOR} is this release's own"
    );
    let (Value::Object(was), Value::Object(now)) = (read(PREDECESSOR), read(SELECTED)) else {
        panic!("the fixtures are objects");
    };
    assert_eq!(
        was.keys().collect::<Vec<_>>(),
        now.keys().collect::<Vec<_>>(),
        "every row of {PREDECESSOR} is there, in order"
    );
}
