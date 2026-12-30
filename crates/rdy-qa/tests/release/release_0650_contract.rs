//! r65014 (D-TXFHR, D-E30RA): the contract fixture of release 0.65.0.
//!
//! `rdy-0650-v1.json` was the current fixture until its successor `rdy-0660-v1.json` (itself
//! succeeded by `rdy-0670-v1.json` and `rdy-0680-v1.json`). It started
//! as a byte copy of `rdy-0640-v1.json`, the fixture release 0.64.0 shipped with, which is
//! frozen from here on, and every selector named it until its successor. The tests here keep every earlier fixture as it was, pin the leaf delta
//! from the predecessor to the tasks of this release, and pin that nothing vanishes: no
//! parameter type, required set, error code or result member of the predecessor is removed.
//! The whole comparison of the fixture with this build is ok14's, in `release_contract.rs` and
//! in rdy-cli's `contract` module, which both select this fixture.
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The predecessor of this release's fixture: the fixture of 0.64.0, frozen from here on.
const PREDECESSOR: &str = "rdy-0640-v1.json";

/// The sha256 of [`PREDECESSOR`], the bytes 0.64.0 shipped. It never moves: a later contract
/// change is a successor fixture, never an edit of that file.
const PREDECESSOR_SHA: &str = "f1000facd7846b7a56cd56f7ab1f20ebd35677bb697388b4ee13fd0092e7ae6e";

/// This release's fixture, which every selector named until its successor [`SUCCESSOR`].
const SELECTED: &str = "rdy-0650-v1.json";

/// The sha256 of [`SELECTED`], its final bytes: 0.65.0 shipped with it, and it is frozen since.
const SELECTED_SHA: &str = "60ffc36670c8a038bc01a60b9ef5faa5c33e288d4bc9ef95c44edbfb1ed01a7a";

/// The successor of [`SELECTED`] that 0.66.0 shipped with. It only feeds the selector
/// and folder-inventory checks: [`SELECTED`], [`PREDECESSOR`] and [`RELEASE_DELTA`] keep pinning
/// the 0.64.0 to 0.65.0 step.
const SUCCESSOR: &str = "rdy-0660-v1.json";

/// The successor of [`SUCCESSOR`] that 0.67.0 shipped with: every selector named it until its own
/// successor [`LATEST`].
const NEXT: &str = "rdy-0670-v1.json";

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
const PREVIOUSLY_SELECTED: [&str; 13] = [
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
    "rdy-0630-v1.json",
    "rdy-0640-v1.json",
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
    (
        "rdy-0610-v1.json",
        "0d8e7c8b0d314269964cb313bed88d80a82f37e20e5f46219e26a9779cf2f1ea",
    ),
    (
        "rdy-0630-v1.json",
        "621c533499f9d6a37e88dc2751d96fc12c0227d1b1dbeaf47236baa54f154518",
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

/// The leaves of this release's delta from [`PREDECESSOR`], each an addition owned by an
/// integrated task of the release. A `changed` leaf is a list that gained members only.
///
/// - Task 8, the hub floor check: the two `E_STORE_FORMAT` texts of a push that needs a store
///   feature the hub's core does not know.
/// - Task 10, the rules hook: the kind `rules` of `rdy hook install` and `remove`, the hidden
///   command `rdy hook run-rules` with the fields of its `SessionStart` reply,
///   `rdy setup --rules-hook`, the `harness_session` parameter of `rdy_session` and the claim
///   keys of `_meta`, with `rdy/harness_session` among them.
/// - Task 12, the recorded floor: the `hub_floors` rows and lines of `rdy status`.
/// - Task 13, the coverage note: `rdy hook check --kind rules`, and the `path:` and `command:`
///   selectors of an instruction.
///
/// The release contract captures no check line of the install checker.
const RELEASE_DELTA: [&str; 13] = [
    // Tasks 10 and 13
    "changed /cli/tree/subcommands/name=hook/subcommands/name=check/args/id=kind/choices",
    // Task 10
    "changed /cli/tree/subcommands/name=hook/subcommands/name=install/args/id=kind/choices",
    // Task 10
    "changed /cli/tree/subcommands/name=hook/subcommands/name=remove/args/id=kind/choices",
    // Task 10
    "added /cli/runtime/probes/hook run-rules",
    // Task 10
    "added /cli/tree/subcommands/name=hook/subcommands/name=run-rules",
    // Task 10
    "added /cli/tree/subcommands/name=setup/args/id=rules_hook",
    // Task 10
    "changed /cli/tree/subcommands/name=setup/groups/id=SetupArgs/args",
    // Task 8
    "added /errors_warnings/templates/HUB_FLOOR_FIX",
    // Task 8
    "added /errors_warnings/templates/HUB_FLOOR_MESSAGE",
    // Task 10
    "added /mcp/tools/rdy_session/input_schema/properties/harness_session",
    // Task 10
    "added /mcp/claim_meta",
    // Task 12
    "added /cli/runtime/probes/status hub floors",
    // Task 13
    "added /schema_packs/instruction_selectors",
];

/// The value at a `/`-separated path of a keyed fixture, if it is there.
fn at<'v>(v: &'v Value, path: &str) -> Option<&'v Value> {
    path.split('/')
        .skip(1)
        .try_fold(v, |v, k| v.as_object()?.get(k))
}

/// r65014: every selector names the latest successor of this release's fixture and no earlier one,
/// every earlier fixture and this release's fixture keep their bytes, and the folder holds those and
/// the successors and no other.
#[test]
fn r65014_contract_0650_names_its_predecessor() {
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
        for former in [SELECTED, SUCCESSOR, NEXT] {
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
    assert_eq!(sha(&bytes(SELECTED)), SELECTED_SHA, "{SELECTED} is frozen");
    let mut names: Vec<String> = std::fs::read_dir(contracts())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut want: Vec<&str> = FROZEN
        .iter()
        .map(|(n, _)| *n)
        .chain([SELECTED, SUCCESSOR, NEXT, LATEST])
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
        "the folder holds every frozen fixture, {SELECTED}, {SUCCESSOR}, {NEXT} and {LATEST}"
    );
}

/// r65014: the leaf delta of the captured build from [`PREDECESSOR`] is exactly the closed set
/// [`RELEASE_DELTA`], each leaf traced to an integrated task of this release, and each an
/// addition: no leaf is removed, a changed list keeps every member it had, in order, and every
/// top-level row of the predecessor is there, in order. The captured error texts are this
/// build's constants; every other row is compared with this build by ok14.
#[test]
fn r65014_contract_0650_matches_the_build() {
    let found = delta(PREDECESSOR, SELECTED);
    let mut ours: Vec<String> = found
        .iter()
        .map(|(path, (kind, _))| format!("{kind} {path}"))
        .collect();
    ours.sort();
    let mut want: Vec<&str> = RELEASE_DELTA.to_vec();
    want.sort();
    assert_eq!(
        ours, want,
        "the delta from {PREDECESSOR} is this release's own"
    );
    let before = keyed(&read(PREDECESSOR));
    for (path, (kind, now)) in &found {
        if kind != "changed" {
            continue;
        }
        let was = at(&before, path).unwrap_or_else(|| panic!("{PREDECESSOR} holds {path}"));
        let (Some(was), Some(now)) = (was.as_array(), now.as_array()) else {
            panic!("{path} is a list");
        };
        let kept: Vec<&Value> = now.iter().filter(|v| was.contains(v)).collect();
        assert_eq!(kept, was.iter().collect::<Vec<_>>(), "{path} only gains");
    }
    let now = read(SELECTED);
    for (name, text) in [
        ("HUB_FLOOR_FIX", rdy_engine::HUB_FLOOR_FIX),
        ("HUB_FLOOR_MESSAGE", rdy_engine::HUB_FLOOR_MESSAGE),
    ] {
        assert_eq!(
            now["errors_warnings"]["templates"][name].as_str(),
            Some(format!("\"{text}\"").as_str()),
            "{name} is the text of this build"
        );
    }
    let meta = &now["mcp"]["claim_meta"];
    assert!(
        meta["keys"]
            .as_array()
            .is_some_and(|k| k.contains(&Value::from(rdy_mcp::claims::HARNESS_SESSION))),
        "the claim keys hold the harness session: {meta}"
    );
    assert_eq!(meta["harness_session"]["accepted"], true, "{meta}");
    assert_eq!(meta["harness_session"]["empty"]["code"], "E_BAD_INPUT");
    let floors = &now["cli"]["runtime"]["probes"]["status hub floors"];
    assert_eq!(floors["known"], serde_json::json!(["from_rdy", "listed"]));
    for member in ["above", "known", "rdy", "remote"] {
        assert!(
            !floors["hub_floors"][0][member].is_null(),
            "a hub_floors row holds {member}: {floors}"
        );
    }
    let selectors = &now["schema_packs"]["instruction_selectors"];
    for (list, want, refused) in [
        ("accepted", ["path:src/**", "command:git push"], false),
        ("refused", ["path:", "command:"], true),
    ] {
        for (i, selector) in want.into_iter().enumerate() {
            let row = &selectors[list][i];
            assert_eq!(row["selector"], selector, "{selectors}");
            assert_eq!(
                row["issues"][0][0] == "E_VALIDATION",
                refused,
                "{selector}: {row}"
            );
        }
    }
    let (Value::Object(was), Value::Object(now)) = (read(PREDECESSOR), now) else {
        panic!("the fixtures are objects");
    };
    assert_eq!(
        was.keys().collect::<Vec<_>>(),
        now.keys().collect::<Vec<_>>(),
        "every row of {PREDECESSOR} is there, in order"
    );
}
