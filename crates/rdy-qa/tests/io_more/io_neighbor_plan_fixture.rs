//! r614 (D-TQ304, D-XDWH6, D-WWAK7): the store feature `neighbor_plan` (incompatible, minimum
//! rdy [`NEIGHBOR_PLAN_REQUIRED_RDY`]) and its frozen fixtures. A PLAN of encoding 2 keeps the
//! encoding-1 body and marks its grouped neighbor evidence and edge-aware outcomes; older PLAN 0
//! and 1 records keep their bytes and ids.
//!
//! The eight frozen members, each written once by [`r614_write_neighbor_plan_fixtures_once`] and
//! never rewritten:
//!
//! - the native store `fixtures/store/neighbor-plan-1/`: `FORMAT`, `FEATURES`, `SPANMAP`, `lock`
//!   and one segment, byte for byte, and no derived index, with its `expect.json`. Its history
//!   is a load of the frozen dump `v4-f1-reduction` (PLAN 0 and PLAN 1 records), then a doc
//!   whose edit owes one subject a neighbor confirm with two causes and another a neighbor
//!   update, a whole PLAN 2 answering the group, a PLAN 2 delta confirming the update with a
//!   reason, and the landing's seal, which keeps the group's cells and the confirmed update. It
//!   was compacted before its own map was frozen.
//! - the dump `fixtures/dump/v4-f1-neighbor-plan.rdydump` of the same project and its expect file.
//!
//! `io_feature_fixture` registers the dump members in `FIRST_USE`.
use crate::io_reduction_fixture::{plan_frames, read_json};
use rdy_engine::Rdy;
use rdy_engine::plan::{PlanAnswerInput, PlanQuery};
use rdy_model::Hash;
use rdy_model::plan::PlanAct;
use rdy_qa::fixtures::{land, write, writer};
use rdy_qa::foreign_fixture;
use rdy_store::dedup::{MapOpen, SpanMap};
use rdy_store::format::{FEATURE_NEIGHBOR_PLAN, FeatureClass, NEIGHBOR_PLAN_REQUIRED_RDY};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The blake3 of the inventory text of the native store files, set when they were written. A
/// change here needs a founder decision, and after publication it is never allowed.
const INVENTORY_BLAKE3: &str = "f0d5910e943d607d4fc4154622f485d34a5ab31679826a1238901a0ef57498b8";
/// The blake3 of the native store's `expect.json`, set when it was written.
const EXPECT_BLAKE3: &str = "39b3448278b58e8c807cd6c2446d8b6c3d7f2911f0fc0c601fcb49e49e097122";

/// The frozen dump the world starts from: it holds PLAN 0 and PLAN 1 records.
const SOURCE: &str = "v4-f1-reduction.rdydump";
pub(crate) const DUMP: &str = "v4-f1-neighbor-plan.rdydump";
pub(crate) const DUMP_EXPECT: &str = "v4-f1-neighbor-plan.expect.json";

/// The view of the seed doc.
const SEED: &str = "nbseed";
/// The view whose edit owes the neighbor items.
const VIEW: &str = "nb";

fn qa_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn fixture_dir() -> PathBuf {
    qa_dir().join("fixtures/store/neighbor-plan-1")
}

fn dump_path(name: &str) -> PathBuf {
    qa_dir().join("fixtures/dump").join(name)
}

/// The eight members the writer creates, in the order it creates them.
fn members() -> Vec<PathBuf> {
    let d = fixture_dir();
    vec![
        dump_path(DUMP),
        dump_path(DUMP_EXPECT),
        d.join("FORMAT"),
        d.join("FEATURES"),
        d.join("SPANMAP"),
        d.join("lock"),
        d.join("segments/seg-000000.log"),
        d.join("expect.json"),
    ]
}

/// Ok when no member exists, else the exact refusal of the writer, for the first one that does.
fn written_once(paths: &[PathBuf]) -> Result<(), String> {
    match paths.iter().find(|p| p.exists()) {
        Some(p) => Err(format!(
            "neighbor plan fixtures are written once; output exists: {}",
            p.display()
        )),
        None => Ok(()),
    }
}

fn pretty(v: &Value) -> Vec<u8> {
    (serde_json::to_string_pretty(v).unwrap() + "\n").into_bytes()
}

/// Writes `bytes` to the new file `p` (create_new); refuses a file that exists.
fn write_new(p: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(p)
        .unwrap_or_else(|e| {
            panic!(
                "neighbor plan fixtures are written once; output exists: {}: {e}",
                p.display()
            )
        });
    std::io::Write::write_all(&mut out, bytes).unwrap();
    out.sync_all().unwrap();
}

/// The world the members hold.
struct World {
    _base: tempfile::TempDir,
    root: PathBuf,
    /// The claims: a and c (the edited causes), s (the grouped subject), p (the neighbor update).
    blocks: BTreeMap<&'static str, String>,
    /// The display id of s's neighbor confirm and of p's neighbor update.
    group: String,
    update: String,
    /// The whole PLAN 2 that answers the group, and the PLAN 2 delta after it.
    full: Hash,
    delta: Hash,
    landing: String,
    seal: Hash,
}

fn build_world() -> World {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("p");
    rdy_engine::load::load(&dump_path(SOURCE), &root).unwrap();
    // the load maps nothing: only this store's own compact builds its map
    if let Ok(map) = SpanMap::load(&root.join(".rdy/store"), MapOpen::ReadOnly) {
        assert_eq!(map.mappings().count(), 0, "a load maps nothing");
    }
    let mut r = Rdy::open(&root).unwrap();
    let w = write(
        &mut r,
        SEED,
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "neighbors", "title": "Neighbors", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s0", "parent": "$d", "fields": {"title": "Terms"}},
            {"op": "create", "type": "entity", "id": "$e", "parent": "$s0", "fields": {"name": "Ledger"}},
            {"op": "create", "type": "section", "id": "$s1", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$a", "parent": "$s1", "body": "A keeps 30 days.",
             "links": {"describes": [{"target": "$e"}]}},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s1", "body": "C stands."},
            {"op": "create", "type": "claim", "id": "$s", "parent": "$s1", "body": "S waits."},
            {"op": "create", "type": "section", "id": "$s2", "parent": "$d", "fields": {"title": "Uses"}},
            {"op": "create", "type": "claim", "id": "$p", "parent": "$s2", "body": "P keeps 30 days.",
             "links": {"describes": [{"target": "$e"}]}}
        ]),
    )
    .unwrap();
    land(&mut r, SEED).unwrap();
    let blocks: BTreeMap<&'static str, String> = ["a", "c", "s", "p"]
        .into_iter()
        .map(|k| (k, w.created[&format!("${k}")].clone()))
        .collect();
    write(
        &mut r,
        VIEW,
        json!([
            {"op": "update", "id": blocks["a"], "body": "A keeps 60 days."},
            {"op": "update", "id": blocks["c"], "body": "C stands firm."}
        ]),
    )
    .unwrap();
    let read = plan_json(&r, &view_query());
    let row = |kind: &str| -> String {
        let rows: Vec<&Value> = read["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["kind"] == kind && i["edge"] == "neighbor")
            .collect();
        assert_eq!(rows.len(), 1, "{read:#}");
        rows[0]["id"].as_str().unwrap().to_string()
    };
    let (group, update) = (row("confirm"), row("update"));
    let answer = |r: &mut Rdy, item: &str, reason: &str| -> Hash {
        r.answer_plan(
            &writer(),
            VIEW,
            &[PlanAnswerInput {
                item: item.into(),
                act: PlanAct::Confirm,
                reason: Some(reason.into()),
            }],
        )
        .unwrap()
    };
    let full = answer(&mut r, &group, "S still holds after both edits");
    let delta = answer(&mut r, &update, "P keeps its own 30 days");
    let landing = land(&mut r, VIEW).unwrap();
    let sealed = plan_json(&r, &landing_query(&landing));
    let seal: Hash = sealed["plan"].as_str().unwrap().parse().unwrap();
    let report = r.compact(false).unwrap();
    eprintln!("compact: {report:?}");
    r.close().unwrap();
    World {
        _base: base,
        root,
        blocks,
        group,
        update,
        full,
        delta,
        landing,
        seal,
    }
}

fn view_query() -> PlanQuery {
    PlanQuery {
        view: Some(VIEW.into()),
        max_tokens: Some(100_000),
        ..Default::default()
    }
}

fn landing_query(landing: &str) -> PlanQuery {
    PlanQuery {
        landing: Some(landing.into()),
        max_tokens: Some(100_000),
        ..Default::default()
    }
}

fn plan_json(r: &Rdy, q: &PlanQuery) -> Value {
    serde_json::to_value(r.read().change_plan(q, "work").unwrap()).unwrap()
}

fn world_json(w: &World) -> Value {
    json!({
        "blocks": w.blocks,
        "group": w.group,
        "update": w.update,
        "full": w.full.to_string(),
        "delta": w.delta.to_string(),
        "landing": w.landing,
        "seal": w.seal.to_string(),
    })
}

/// The PLAN frames of the store at `root`: each named one's id, encoding, form and length, and
/// the count of frames of each encoding.
fn frames_json(root: &Path, named: &Value) -> Value {
    let frames = plan_frames(root);
    let one = |key: &str| {
        let h: Hash = named[key].as_str().unwrap().parse().unwrap();
        let (version, form, len) = &frames[&h];
        json!({"id": h.to_string(), "encoding": version, "form": form, "len": len})
    };
    let mut by_encoding: BTreeMap<String, usize> = BTreeMap::new();
    for (v, _, _) in frames.values() {
        *by_encoding.entry(v.to_string()).or_default() += 1;
    }
    json!({
        "full": one("full"),
        "delta": one("delta"),
        "seal": one("seal"),
        "by_encoding": by_encoding,
    })
}

/// The sealed rows of the landing, as a plan read shows them.
fn sealed_rows(root: &Path, landing: &str) -> Value {
    let r = Rdy::open(root).unwrap();
    let v = plan_json(&r, &landing_query(landing));
    r.close().unwrap();
    json!({"plan": v["plan"], "items": v["items"], "counts": v["counts"]})
}

/// The mapped target bytes of the map in `store` by class, and its row count.
fn span_facts(store: &Path) -> Value {
    let map = SpanMap::load(store, MapOpen::ReadOnly).unwrap();
    let mut by: BTreeMap<String, u64> = BTreeMap::new();
    for m in map.mappings() {
        let k = m.target.raw_kind & !rdy_store::codec::VERSIONED;
        *by.entry(k.to_string()).or_default() += u64::from(m.target.len);
    }
    json!({
        "rows": map.rows(),
        "through": map.through().map(|l| json!([l.segment, l.offset])),
        "mapped": by,
    })
}

/// The producer commit: the commit the code that wrote the fixture is at.
fn producer_commit() -> String {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git rev-parse HEAD");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// The open facts of the project at `root`: rebuilt index, full fsck and store facts.
fn opened_facts(root: &Path) -> Value {
    let mut r = Rdy::open(root).unwrap();
    r.reindex().unwrap();
    let report = r.fsck().unwrap_or_else(|e| panic!("fsck failed: {e:?}"));
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let facts = foreign_fixture::store_facts(&r);
    r.close().unwrap();
    facts
}

/// The facts every read of the world must keep: the plan frames and the sealed rows.
fn kept_facts(root: &Path, world: &Value) -> Value {
    json!({
        "plans": frames_json(root, world),
        "sealed": sealed_rows(root, world["landing"].as_str().unwrap()),
    })
}

/// Writes the eight members once, from one world. Run by hand, never by the gate, after the
/// readers fail: `cargo test -p rdy-qa --release --test io
/// io_neighbor_plan_fixture::r614_write_neighbor_plan_fixtures_once -- --ignored --exact`. It
/// checks every member first and refuses when any exists.
#[test]
#[ignore]
fn r614_write_neighbor_plan_fixtures_once() {
    if let Err(e) = written_once(&members()) {
        panic!("{e}");
    }
    let dir = fixture_dir();
    let w = build_world();
    let store = w.root.join(".rdy/store");
    let copied = foreign_fixture::store_files(&store);
    assert_eq!(
        copied,
        [
            "FEATURES",
            "FORMAT",
            "SPANMAP",
            "lock",
            "segments/seg-000000.log"
        ],
        "one segment"
    );
    let world = world_json(&w);
    let kept = kept_facts(&w.root, &world);
    // the forms the world is about: a whole PLAN 2, a PLAN 2 delta, older encodings kept, the
    // complete group sealed and the confirmed neighbor update
    let plans = &kept["plans"];
    assert_eq!(plans["full"]["encoding"], 2, "{plans}");
    assert!(plans["full"]["form"].get("full").is_some(), "{plans}");
    assert_eq!(plans["delta"]["encoding"], 2, "{plans}");
    assert!(plans["delta"]["form"].get("delta").is_some(), "{plans}");
    assert_eq!(plans["seal"]["encoding"], 2, "{plans}");
    for old in ["0", "1"] {
        assert!(
            plans["by_encoding"][old].as_u64().unwrap_or(0) > 0,
            "{plans}"
        );
    }
    let rows = kept["sealed"]["items"].as_array().unwrap();
    let group = rows.iter().find(|i| i["id"] == json!(w.group)).unwrap();
    assert_eq!(group["causes"].as_array().unwrap().len(), 2, "{group}");
    assert_eq!(group["outcome"], "confirmed");
    let update = rows.iter().find(|i| i["id"] == json!(w.update)).unwrap();
    assert_eq!(
        (&update["kind"], &update["edge"], &update["outcome"]),
        (&json!("update"), &json!("neighbor"), &json!("confirmed"))
    );

    let scratch = tempfile::tempdir().unwrap();
    // the whole dump
    let dumped = scratch.path().join("p.rdydump");
    let r = Rdy::open(&w.root).unwrap();
    r.read().dump(&dumped).unwrap();
    r.close().unwrap();
    let dump_bytes = std::fs::read(&dumped).unwrap();
    write_new(&dump_path(DUMP), &dump_bytes);
    let v = json!({
        "published": false,
        "rdy": env!("CARGO_PKG_VERSION"),
        "required_rdy": NEIGHBOR_PLAN_REQUIRED_RDY,
        "formats": rdy_qa::chain_fixture::current_formats(),
        "source": SOURCE,
        "world": world,
        "kept": kept,
        "file": foreign_fixture::dump_file_facts(&dump_path(DUMP)),
        "whole": foreign_fixture::dump_load_facts(&dump_path(DUMP), &scratch.path().join("loaded")),
    });
    let bytes = pretty(&v);
    write_new(&dump_path(DUMP_EXPECT), &bytes);
    eprintln!("{DUMP} blake3 {}", Hash::of(&dump_bytes));
    eprintln!("{DUMP_EXPECT} blake3 {}", Hash::of(&bytes));

    // the native store
    for f in [
        "FORMAT",
        "FEATURES",
        "SPANMAP",
        "lock",
        "segments/seg-000000.log",
    ] {
        write_new(&dir.join(f), &std::fs::read(store.join(f)).unwrap());
    }
    let (_base, root) = foreign_fixture::project_copy(&dir);
    let expect = json!({
        "published": false,
        "producer_commit": producer_commit(),
        "rdy": env!("CARGO_PKG_VERSION"),
        "required_rdy": NEIGHBOR_PLAN_REQUIRED_RDY,
        "source": SOURCE,
        "world": world,
        "kept": kept,
        "inventory": foreign_fixture::inventory(&dir),
        "spans": span_facts(&dir),
        "store": opened_facts(&root),
    });
    let bytes = pretty(&expect);
    write_new(&dir.join("expect.json"), &bytes);
    eprintln!(
        "INVENTORY_BLAKE3 {}",
        Hash::of(foreign_fixture::inventory_text(&dir).as_bytes())
    );
    eprintln!("EXPECT_BLAKE3 {}", Hash::of(&bytes));
}

/// The length and blake3 of each native fixture file, by relative path, and of the dump pair.
fn source_digests() -> BTreeMap<String, (u64, String)> {
    let mut out: BTreeMap<String, (u64, String)> = foreign_fixture::files_under(&fixture_dir())
        .into_iter()
        .map(|f| {
            let d = foreign_fixture::digest_of(&fixture_dir().join(&f));
            (f, d)
        })
        .collect();
    for name in [DUMP, DUMP_EXPECT] {
        out.insert(
            format!("dump/{name}"),
            foreign_fixture::digest_of(&dump_path(name)),
        );
    }
    out
}

/// r614: the feature is registered as incompatible at 0.61.0 and frozen in `FIRST_USE`; every
/// frozen digest matches; the output set is exactly the eight members; an older reader refuses
/// the store; and a second generation refuses without changing a byte.
#[test]
fn r614_neighbor_plan_fixture_is_immutable() {
    let reg = rdy_store::format::registered_features()
        .into_iter()
        .find(|f| f.name == FEATURE_NEIGHBOR_PLAN)
        .unwrap();
    assert_eq!(reg.class, FeatureClass::Incompatible);
    assert_eq!(reg.required_rdy, NEIGHBOR_PLAN_REQUIRED_RDY);
    assert_eq!(NEIGHBOR_PLAN_REQUIRED_RDY, "0.61.0");
    let first_use = crate::io_feature_fixture::dump_members();
    for m in [DUMP, DUMP_EXPECT] {
        assert!(first_use.contains(&m), "{m}");
    }

    let dir = fixture_dir();
    let before = source_digests();
    let want = read_json(&dir.join("expect.json"));
    assert_eq!(
        foreign_fixture::files_under(&dir),
        [
            "FEATURES",
            "FORMAT",
            "SPANMAP",
            "expect.json",
            "lock",
            "segments/seg-000000.log"
        ],
        "one segment and no derived index"
    );
    let mut dumps: Vec<String> = std::fs::read_dir(qa_dir().join("fixtures/dump"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("v4-f1-neighbor-plan"))
        .collect();
    dumps.sort();
    assert_eq!(
        dumps,
        [DUMP_EXPECT, DUMP],
        "the dump pair and no other member"
    );
    assert_eq!(want["inventory"], foreign_fixture::inventory(&dir));
    assert_eq!(
        Hash::of(foreign_fixture::inventory_text(&dir).as_bytes()).to_string(),
        INVENTORY_BLAKE3
    );
    assert_eq!(
        foreign_fixture::digest_of(&dir.join("expect.json")).1,
        EXPECT_BLAKE3
    );
    for f in [dir.join("expect.json"), dump_path(DUMP_EXPECT)] {
        let written = std::fs::read_to_string(&f).unwrap();
        for bad in ["/Users", "/home/", "/tmp", "/var/", "\\\\", ":\\"] {
            assert!(!written.contains(bad), "{} names {bad}", f.display());
        }
    }
    assert_eq!(span_facts(&dir), want["spans"]);
    assert!(
        want["store"]["manifest"]["features"]
            .as_array()
            .unwrap()
            .contains(&serde_json::to_value(&reg).unwrap()),
        "the manifest holds neighbor_plan"
    );

    // an older rdy, which does not know the feature, refuses the store
    {
        let (_b, older) = foreign_fixture::project_copy(&dir);
        let _old = rdy_store::format::older_reader_for_tests(&[FEATURE_NEIGHBOR_PLAN]);
        let e = Rdy::open(&older).err().expect("an older rdy refuses it");
        assert_eq!(e.code, "E_STORE_FORMAT", "{e:?}");
        assert!(
            e.message
                .contains("store feature neighbor_plan needs rdy 0.61.0"),
            "{e:?}"
        );
    }

    // the writer refuses the first member, with its exact text, and writes nothing
    let refused = written_once(&members()).unwrap_err();
    assert_eq!(
        refused,
        format!(
            "neighbor plan fixtures are written once; output exists: {}",
            members()[0].display()
        )
    );
    let generated = std::panic::catch_unwind(r614_write_neighbor_plan_fixtures_once);
    assert!(generated.is_err(), "a second generation refuses");
    assert_eq!(
        source_digests(),
        before,
        "the checked-in files never change"
    );
}

/// r614: a copy of the native store opens with no upgrade step, reindexes, passes fsck, dumps
/// and loads. After each read the stored identities, both encoding-2 record forms, the complete
/// stored cause group and the confirmed neighbor update are the recorded ones; the frozen dump
/// loads to the same.
#[test]
fn r614_neighbor_plan_fixture_round_trips() {
    let dir = fixture_dir();
    let want = read_json(&dir.join("expect.json"));
    let world = &want["world"];
    let (base, root) = foreign_fixture::project_copy(&dir);
    let plan = rdy_store::upgrade::inspect(&root.join(".rdy/store")).unwrap();
    assert!(plan.steps.is_empty(), "no step: {:?}", plan.steps);
    let check = |root: &Path, what: &str| {
        assert_eq!(kept_facts(root, world), want["kept"], "{what}");
        let sealed = &want["kept"]["sealed"]["items"];
        let group = sealed
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == world["group"])
            .unwrap();
        let mut causes = vec![
            world["blocks"]["a"].as_str().unwrap(),
            world["blocks"]["c"].as_str().unwrap(),
        ];
        causes.sort();
        assert_eq!(group["causes"], json!(causes), "{what}");
        assert_eq!(group["outcome"], "confirmed", "{what}");
        let update = sealed
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == world["update"])
            .unwrap();
        assert_eq!(
            (&update["edge"], &update["outcome"]),
            (&json!("neighbor"), &json!("confirmed")),
            "{what}"
        );
        assert_eq!(want["kept"]["plans"]["full"]["encoding"], 2);
        assert_eq!(want["kept"]["plans"]["delta"]["encoding"], 2);
    };
    // open and reindex, then fsck
    let store = opened_facts(&root);
    for member in want["store"].as_object().unwrap().keys() {
        assert_eq!(store[member], want["store"][member], "{member}");
    }
    check(&root, "the copy");
    // a missing index rebuilds to the same
    std::fs::remove_file(root.join(".rdy/store/index.redb")).unwrap();
    check(&root, "a rebuilt index");
    // a dump and a load of it
    let dumped = base.path().join("again.rdydump");
    let r = Rdy::open(&root).unwrap();
    r.read().dump(&dumped).unwrap();
    r.close().unwrap();
    let loaded = base.path().join("loaded");
    rdy_engine::load::load(&dumped, &loaded).unwrap();
    opened_facts(&loaded);
    check(&loaded, "a load of its dump");
    // the frozen dump loads to the same
    let frozen = base.path().join("frozen");
    rdy_engine::load::load(&dump_path(DUMP), &frozen).unwrap();
    opened_facts(&frozen);
    check(&frozen, "a load of the frozen dump");
    let expect = read_json(&dump_path(DUMP_EXPECT));
    assert_eq!(expect["kept"], want["kept"]);
    assert_eq!(expect["world"], want["world"]);
}
