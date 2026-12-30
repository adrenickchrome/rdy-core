//! r68011 (D-TXFHR, D-E30RA): the contract fixture of release 0.68.0.
//!
//! `rdy-0680-v1.json` was current until `rdy-0700-v1.json` succeeded it. It began as
//! a byte copy of `rdy-0670-v1.json`,
//! the fixture release 0.67.0 shipped with, which is frozen from here on, and every selector
//! names the successor. The tests here keep every earlier fixture as it was, pin the leaf delta
//! from the predecessor to the changes of this release, and pin that nothing vanishes: no
//! parameter type, required set, error code or result member of the predecessor is removed.
//! The whole comparison of the fixture with this build is ok14's, in `release_contract.rs` and
//! in rdy-cli's `contract` module, which both select this fixture.
use rdy_model::Hash;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The predecessor of this release's fixture: the fixture of 0.67.0, frozen from here on.
const PREDECESSOR: &str = "rdy-0670-v1.json";

/// The sha256 of [`PREDECESSOR`], the bytes 0.67.0 shipped. It never moves: a later contract
/// change is a successor fixture, never an edit of that file.
const PREDECESSOR_SHA: &str = "ae12effedbadf18ebc3c09c47bd1fbd77a7ccadefe15e889eff2832d38a12f09";

/// This release's fixture, which every selector names.
const SELECTED: &str = "rdy-0680-v1.json";

/// The successor of [`SELECTED`].
const SUCCESSOR: &str = "rdy-0700-v1.json";

/// The wire fixtures recaptured after this release: their files are no longer the copies whose
/// digest this release's fixture captured.
const RECAPTURED_LATER: [&str; 1] = ["sync-client-wire-v2.json"];

/// The source file of each current-fixture selector, from the workspace root.
const SELECTORS: [&str; 3] = [
    "crates/rdy-qa/tests/release/release_contract.rs",
    "crates/rdy-cli/src/contract.rs",
    "crates/rdy-qa/tests/cli/cli_rules.rs",
];

/// The fixtures that a selector named before this release's fixture. No selector names one now.
/// (`release-1.json` is no earlier selection: the released baseline stays a named source.)
const PREVIOUSLY_SELECTED: [&str; 16] = [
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
    "rdy-0650-v1.json",
    "rdy-0660-v1.json",
    "rdy-0670-v1.json",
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
    (
        "rdy-0640-v1.json",
        "f1000facd7846b7a56cd56f7ab1f20ebd35677bb697388b4ee13fd0092e7ae6e",
    ),
    (
        "rdy-0650-v1.json",
        "60ffc36670c8a038bc01a60b9ef5faa5c33e288d4bc9ef95c44edbfb1ed01a7a",
    ),
    (
        "rdy-0660-v1.json",
        "c00115c51fe041b5d46b92f08ccd312cf93f6002f3ac572906d6811cd50087f6",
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

/// The leaves of this release's delta from [`PREDECESSOR`], each owned by a change of the
/// release. A `changed` leaf is a text in both fixtures.
///
/// - The hub's pull cursor: the known pull form, the get request and the reply carry an optional
///   `cursor`, and core's copies of the hub's sync wire fixtures v1, v2, v3a and v4 follow the
///   hub's. Each of the four keeps its name and moves its captured length and digest. Fixture v5
///   and v6 and every other sync fixture keep theirs.
///
/// No other change of the release moves a captured leaf: the status config reads, the gate
/// output lines, the default feature of rdy-qa and the transition baseline file under
/// `.rdy/run` are outside every captured row.
const RELEASE_DELTA: [&str; 4] = [
    "changed /sync/fixture_digests/sync-client-wire-v1.json",
    "changed /sync/fixture_digests/sync-client-wire-v2.json",
    "changed /sync/fixture_digests/sync-client-wire-v3a.json",
    "changed /sync/fixture_digests/sync-client-wire-v4.json",
];

/// The wire fixtures the hub's pull cursor changed, each with the engine constant that pins its
/// sha256.
const CURSOR_FIXTURES: [(&str, &str); 4] = [
    ("sync-client-wire-v1.json", "FIXTURE_SHA256"),
    ("sync-client-wire-v2.json", "FIXTURE_V2_SHA256"),
    ("sync-client-wire-v3a.json", "FIXTURE_V3A_SHA256"),
    ("sync-client-wire-v4.json", "FIXTURE_V4_SHA256"),
];

/// The value at a `/`-separated path of a keyed fixture, if it is there.
fn at<'v>(v: &'v Value, path: &str) -> Option<&'v Value> {
    path.split('/')
        .skip(1)
        .try_fold(v, |v, k| v.as_object()?.get(k))
}

/// r68011: every selector names this release's fixture and no earlier one, every earlier fixture
/// keeps its bytes, and the folder holds those and this release's fixture and no other.
#[test]
fn r68011_contract_0680_names_its_predecessor() {
    for file in SELECTORS {
        let text =
            std::fs::read_to_string(root().join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert!(
            text.contains(&format!(
                "fixtures/contracts/{}\"",
                crate::release_ae3_contract::selected_by(file)
            )),
            "{file} selects {SUCCESSOR}"
        );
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
        .chain([SELECTED, SUCCESSOR])
        .chain(["m5c-v1.json"])
        .chain(["ae3-v1.json"])
        .chain(["rdy-0720-v1.json"])
        .chain(["rdy-0740-v1.json"])
        .chain(["rdy-0750-v1.json"])
        .collect();
    want.sort();
    assert_eq!(
        names, want,
        "the folder holds every frozen fixture and {SELECTED}"
    );
}

/// r68011: the leaf delta of the captured build from [`PREDECESSOR`] is exactly the closed set
/// [`RELEASE_DELTA`]: no leaf is removed or renamed, each changed leaf is a text in both
/// fixtures, and every top-level row of the predecessor is there, in order. Each changed wire
/// digest is this build's, but for [`RECAPTURED_LATER`]; ok14 compares the current fixture with
/// this build.
#[test]
fn r68011_contract_0680_matches_the_build() {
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
        match kind.as_str() {
            "added" => assert!(at(&before, path).is_none(), "{path} is new"),
            "changed" => assert!(
                now.is_string() && at(&before, path).is_some_and(Value::is_string),
                "{path} is a text in both fixtures"
            ),
            _ => panic!("{path}: no leaf is removed or renamed ({kind})"),
        }
    }
    let now = read(SELECTED);
    let wire = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/sync");
    for path in found
        .keys()
        .filter(|p| p.starts_with("/sync/fixture_digests/"))
    {
        let name = path.rsplit('/').next().unwrap();
        if RECAPTURED_LATER.contains(&name) {
            // the file moved since: the frozen fixture keeps this digest, and
            // `r68011_cursor_fixture_digest_matches_engine` pins the engine to the file
            continue;
        }
        let file = std::fs::read(wire.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            now["sync"]["fixture_digests"][name].as_str(),
            Some(format!("{} {}", file.len(), Hash::of(&file)).as_str()),
            "{name} is the digest of the wire copy in this build"
        );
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

/// The quoted text after `const <name>: &str = ` in `source`.
fn const_str<'s>(source: &'s str, name: &str) -> &'s str {
    let head = format!("const {name}: &str = \"");
    let from = source
        .find(&head)
        .unwrap_or_else(|| panic!("{name} is a constant of the engine's wire test"))
        + head.len();
    let len = source[from..].find('"').expect("the constant's text ends");
    &source[from..from + len]
}

/// r68011: the four wire fixtures the hub's pull cursor changed are the ones the engine's wire
/// test includes and pins: the engine reads each from this crate's fixture folder, its pinned
/// sha256 is that file's, and the captured digest of the file in the fixture is its length and
/// hash, but for [`RECAPTURED_LATER`]. Every older wire digest of the predecessor is kept as it
/// was, and so is every digest the cursor left alone.
#[test]
fn r68011_cursor_fixture_digest_matches_engine() {
    let engine = std::fs::read_to_string(root().join("crates/rdy-engine/tests/hub_sync_wire.rs"))
        .expect("the engine's wire test");
    let wire = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/sync");
    let was = read(PREDECESSOR);
    let now = read(SELECTED);
    for (name, constant) in CURSOR_FIXTURES {
        assert!(
            engine.contains(&format!(
                "include_bytes!(\"../../rdy-qa/fixtures/sync/{name}\")"
            )),
            "the engine's wire test includes {name} from this crate"
        );
        let file = std::fs::read(wire.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            sha(&file),
            const_str(&engine, constant),
            "{name} is the file the engine pins ({constant})"
        );
        let captured = now["sync"]["fixture_digests"][name].as_str();
        if !RECAPTURED_LATER.contains(&name) {
            assert_eq!(
                captured,
                Some(format!("{} {}", file.len(), Hash::of(&file)).as_str()),
                "{name} is captured as this build's file"
            );
        }
        assert_ne!(
            captured,
            was["sync"]["fixture_digests"][name].as_str(),
            "{name} moved from the predecessor's digest"
        );
    }
    let (Some(was), Some(now)) = (
        was["sync"]["fixture_digests"].as_object(),
        now["sync"]["fixture_digests"].as_object(),
    ) else {
        panic!("the fixture digests are objects");
    };
    for (name, digest) in was {
        if CURSOR_FIXTURES.iter().any(|(n, _)| n == name) {
            continue;
        }
        assert_eq!(now.get(name), Some(digest), "{name} keeps its digest");
    }
    assert_eq!(now.len(), was.len(), "the cursor adds no wire fixture file");
}
