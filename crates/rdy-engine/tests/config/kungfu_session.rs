//! r6204 (D-FPHWP, D-Y18E1, D-A8N0E, O4): session-bound kungfu values and the ruleset inventory.
//!
//! A value binds the caller's actor and run, one ruleset's handle and rows, and the project's
//! private secret in `.rdy/run/kungfu-secret`. The inventory lists every ruleset of every layer
//! with its rows' selectors and text digests, and never their text. Nothing here changes the
//! delivered instructions yet: the static values stay until the delivery is wired.
use crate::common;

use rdy_engine::embedded_guide;
use rdy_engine::engine::{Engine, Local};
use rdy_engine::foreign_delivery::take_delivery;
use rdy_engine::instruction_coverage::{ToolInput, covering_tool, uncovered};
use rdy_engine::instructions::{
    self, BOUNDS, Bounds, Caller, Inventory, InventoryEntry, Layer, LoadRequest,
};
use rdy_engine::kungfu;
use rdy_engine::kungfu_counts::{Hooks, Recorder};
use rdy_engine::kungfu_session::{
    RulesetText, SECRET_BYTES, SECRET_FIX, SECRET_LOCK_NAME, SECRET_MESSAGE, SECRET_NAME,
    SessionValues,
};
use rdy_engine::*;
use rdy_model::foreign::selection_identity;
use rdy_model::foreign::{ForeignDerived, ForeignPublication, ForeignSource, ForeignVersion};
use rdy_model::*;
use rdy_store::codec;
use rdy_store::format::baseline_features;
use rdy_store::kinds;
use rdy_store::object_refs::ObjectKey;
use rdy_store::pio;
use rdy_store::sync_stream::{DeliveryRecord, StreamHeader, StreamRecord, StreamWriter};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};

const AGENT: &str = "agent:builder";

fn caller(actor: &str, run: Option<&str>) -> Caller {
    Caller {
        actor: actor.into(),
        run: run.map(str::to_string),
    }
}

fn text(handle: &str, rows: &[(&str, &str)]) -> RulesetText {
    RulesetText {
        handle: handle.into(),
        rows: rows
            .iter()
            .map(|(i, t)| (i.to_string(), t.to_string()))
            .collect(),
    }
}

/// A `.rdy` directory with nothing in it, under a temporary directory.
fn bare() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let rdy = tmp.path().join(".rdy");
    fs::create_dir(&rdy).unwrap();
    (tmp, rdy)
}

fn secret_path(rdy: &Path) -> PathBuf {
    rdy.join("run").join(SECRET_NAME)
}

/// A random source that fills every byte with `n`.
fn fixed(n: u8) -> impl Fn(&mut [u8]) -> io::Result<()> + Sync {
    move |buf: &mut [u8]| {
        buf.fill(n);
        Ok(())
    }
}

/// A random source that must not be called.
fn never(buf: &mut [u8]) -> io::Result<()> {
    let _ = buf;
    panic!("the random source was called although a secret exists")
}

/// The closed derivation, written out independently of the engine.
fn reference(secret: &[u8], c: &Caller, r: &RulesetText) -> String {
    fn lp(h: &mut Sha256, b: &[u8]) {
        h.update((b.len() as u64).to_le_bytes());
        h.update(b);
    }
    let mut h = Sha256::new();
    h.update(b"rdy-kungfu-session-1\0");
    h.update(secret);
    lp(&mut h, c.actor.as_bytes());
    match &c.run {
        None => h.update([0u8]),
        Some(run) => {
            h.update([1u8]);
            lp(&mut h, run.as_bytes());
        }
    }
    lp(&mut h, r.handle.as_bytes());
    h.update((r.rows.len() as u64).to_le_bytes());
    for (id, t) in &r.rows {
        lp(&mut h, id.as_bytes());
        lp(&mut h, t.as_bytes());
    }
    let d = h.finalize();
    format!("kf-{:02x}{:02x}{:02x}{:02x}", d[0], d[1], d[2], d[3])
}

fn sha_hex(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

fn assert_secret_refusal(e: &RdyError, case: &str) {
    assert_eq!(e.code, "E_IO", "{case}: {e:?}");
    assert_eq!(e.message, SECRET_MESSAGE, "{case}");
    assert_eq!(e.fix, SECRET_FIX, "{case}");
    assert!(e.issues.is_empty(), "{case}");
}

#[test]
fn r6204_value_is_bound_to_actor_run_text_and_project() {
    assert_eq!(SECRET_BYTES, 32);
    assert_eq!(SECRET_MESSAGE, "cannot read the private kungfu secret");
    assert_eq!(
        SECRET_FIX,
        "repair .rdy/run/kungfu-secret, then load the ruleset again"
    );
    let (_t, rdy) = bare();
    let sv = SessionValues::open_with(&rdy, &fixed(7)).unwrap();
    let secret = [7u8; 32];
    assert_eq!(fs::read(secret_path(&rdy)).unwrap(), secret);
    let write = text("rdy:write", &[("ai-AAAAA", "Write rules.\n")]);
    // golden values, computed outside rdy: absent run is byte 0, a run is byte 1 and its bytes
    assert_eq!(sv.value(&caller(AGENT, None), &write), "kf-98b5626e");
    assert_eq!(sv.value(&caller(AGENT, Some("r-1")), &write), "kf-ba2f7f85");
    assert_eq!(
        sv.value(&caller(AGENT, None), &text("rdy:write", &[])),
        "kf-2857d199"
    );
    // every input moves the value, and the independent derivation agrees each time
    let other = {
        let (t, rdy2) = bare();
        (t, SessionValues::open_with(&rdy2, &fixed(8)).unwrap())
    };
    let cases: Vec<(&str, &SessionValues, [u8; 32], Caller, RulesetText)> = vec![
        ("base", &sv, secret, caller(AGENT, None), write.clone()),
        (
            "actor",
            &sv,
            secret,
            caller("agent:other", None),
            write.clone(),
        ),
        (
            "empty run",
            &sv,
            secret,
            caller(AGENT, Some("")),
            write.clone(),
        ),
        (
            "run",
            &sv,
            secret,
            caller(AGENT, Some("r-1")),
            write.clone(),
        ),
        (
            "other run",
            &sv,
            secret,
            caller(AGENT, Some("r-2")),
            write.clone(),
        ),
        (
            "handle",
            &sv,
            secret,
            caller(AGENT, None),
            text("rdy:read", &[("ai-AAAAA", "Write rules.\n")]),
        ),
        (
            "text",
            &sv,
            secret,
            caller(AGENT, None),
            text("rdy:write", &[("ai-AAAAA", "Write rules!\n")]),
        ),
        (
            "row id",
            &sv,
            secret,
            caller(AGENT, None),
            text("rdy:write", &[("ai-BBBBB", "Write rules.\n")]),
        ),
        (
            "two rows",
            &sv,
            secret,
            caller(AGENT, None),
            text("rdy:write", &[("a", "x"), ("b", "y")]),
        ),
        (
            "row order",
            &sv,
            secret,
            caller(AGENT, None),
            text("rdy:write", &[("b", "y"), ("a", "x")]),
        ),
        (
            "row boundary",
            &sv,
            secret,
            caller(AGENT, None),
            text("rdy:write", &[("ax", ""), ("b", "y")]),
        ),
        (
            "empty row added",
            &sv,
            secret,
            caller(AGENT, None),
            text("rdy:write", &[("a", "x"), ("b", "y"), ("", "")]),
        ),
        (
            "project secret",
            &other.1,
            [8u8; 32],
            caller(AGENT, None),
            write.clone(),
        ),
    ];
    let mut seen = BTreeSet::new();
    for (name, values, key, c, r) in &cases {
        let v = values.value(c, r);
        assert_eq!(v, reference(key, c, r), "{name}");
        assert_eq!(v.len(), kungfu::VALUE_BYTES, "{name}");
        assert!(v.starts_with("kf-"), "{name}");
        assert!(
            v[3..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{name}: {v}"
        );
        assert!(seen.insert(v.clone()), "{name} repeats {v}");
    }
    // the actor/run boundary is length-prefixed: moving bytes between them changes the value
    assert_ne!(
        sv.value(&caller("ab", Some("c")), &write),
        sv.value(&caller("a", Some("bc")), &write)
    );
    // the same project secret gives the same value on a second open
    let again = SessionValues::open_with(&rdy, &never).unwrap();
    assert_eq!(
        again.value(&caller(AGENT, None), &write),
        sv.value(&caller(AGENT, None), &write)
    );
    // a projectless server: one process-local secret, no path made
    let a = SessionValues::ephemeral().unwrap();
    let b = SessionValues::ephemeral().unwrap();
    assert_eq!(
        a.value(&caller(AGENT, None), &write),
        b.value(&caller(AGENT, None), &write)
    );
    let local = SessionValues::ephemeral_with(&fixed(7)).unwrap();
    assert_eq!(
        local.value(&caller(AGENT, None), &write),
        "kf-98b5626e",
        "an ephemeral secret derives like a project secret"
    );
    // the debug form names no secret byte
    assert_eq!(format!("{sv:?}"), "SessionValues { .. }");
}

// -------------------------------------------------------------------------------------------
// A project with project, person and cited rulesets (the cited fixture follows rpl22).
// -------------------------------------------------------------------------------------------

fn id(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

fn writer() -> Session {
    Session::human("human:founder".into(), Role::Writer).unwrap()
}

fn founder() -> Session {
    Session::human("human:founder".into(), Role::Approver).unwrap()
}

fn write(r: &mut Rdy, view: &str, ops: Value) -> WriteResult {
    r.write(
        &writer(),
        WriteRequest {
            view: view.into(),
            ops: parse_ops(ops.as_array().unwrap().clone()).unwrap(),
            justification: None,
            message: format!("write to {view}"),
        },
    )
    .unwrap_or_else(|e| panic!("write to {view}: {e:?}"))
}

fn land(r: &mut Rdy, view: &str) {
    let p = r
        .propose(&writer(), view, view, Some(common::TEST_SUMMARY))
        .unwrap();
    common::confirm_exceptions(r, &founder(), &p);
    r.land(&founder(), &p.id)
        .unwrap_or_else(|e| panic!("land {view}: {e:?}"));
}

fn blk(
    id_: &str,
    ty: &str,
    parent: Option<&str>,
    body: &str,
    fields: Vec<(&str, FieldValue)>,
) -> Block {
    Block {
        id: id(id_),
        block_type: ty.into(),
        parent: parent.map(id),
        order: "V".into(),
        fields: fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        body: body.into(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

fn s(v: &str) -> FieldValue {
    FieldValue::Str(v.into())
}

fn rule(id_: &str, parent: &str, body: &str, sels: &[&str], reason: &str) -> Block {
    let mut b = blk(
        id_,
        "instruction",
        Some(parent),
        body,
        vec![(
            "applies_to",
            FieldValue::List(sels.iter().map(|x| s(x)).collect()),
        )],
    );
    b.links.insert(
        "decided_by".into(),
        vec![Link {
            target: id(reason),
            part: None,
        }],
    );
    b
}

fn stream(dir: &Path, name: &str, from: RepoId, profile: &str, selected: &[&Block]) -> File {
    let mut selected = selected.to_vec();
    selected.sort_by(|a, b| a.id.cmp(&b.id));
    let versions: Vec<ForeignVersion> = selected
        .iter()
        .map(|b| ForeignVersion {
            id: b.id.clone(),
            version: b.version_hash(),
            content: b.content_hash(),
            encoding: 0,
            derived: ForeignDerived {
                status: None,
                lifecycle: None,
                superseded_by: vec![],
            },
        })
        .collect();
    let delivery = DeliveryRecord {
        publication: ForeignPublication {
            tag: name.into(),
            profile: profile.into(),
            profile_version: None,
        },
        selection: selection_identity(versions.iter().map(|v| (&v.id, &v.version))).unwrap(),
        versions,
        shells: vec![],
    };
    let header = StreamHeader::link_delivery(baseline_features(), from, Hash::of(name.as_bytes()));
    let mut w = StreamWriter::new_delivery(Vec::new(), &header, &delivery).unwrap();
    for b in &selected {
        let o = codec::encode_new(kinds::BLOCK, *b);
        w.record(&StreamRecord::Present {
            key: ObjectKey {
                kind: kinds::BLOCK,
                hash: Hash::of(&o.payload),
            },
            encoding: o.version,
            payload: o.payload,
        })
        .unwrap();
    }
    let path = dir.join(name);
    fs::write(&path, w.finish().unwrap().0).unwrap();
    File::open(path).unwrap()
}

/// Writes a landed ruleset `name` whose instructions have the bodies and selectors of `rules`;
/// returns the doc id and the instruction ids.
fn local_rules(r: &mut Rdy, name: &str, rules: &[(&str, &[&str])]) -> (String, Vec<String>) {
    let w = write(
        r,
        name,
        json!([
            {"op": "create", "type": "doc", "id": "$d",
             "fields": {"name": name, "title": name, "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d",
             "fields": {"title": "Reasons"}}
        ]),
    );
    let doc = w.created["$d"].clone();
    let d = r
        .decide(
            &writer(),
            name,
            DecisionInput {
                parent: w.created["$s"].clone(),
                statement: format!("{name} is decided"),
                ..Default::default()
            },
        )
        .unwrap()
        .created["$decision"]
        .clone();
    let ops: Vec<Value> = rules
        .iter()
        .enumerate()
        .map(|(i, (body, sels))| {
            json!({"op": "create", "type": "instruction", "id": format!("$i{i}"),
                   "parent": doc, "fields": {"applies_to": sels}, "body": body,
                   "links": {"decided_by": [{"target": d}]}})
        })
        .collect();
    let w = write(r, name, Value::Array(ops));
    land(r, name);
    let ids = (0..rules.len())
        .map(|i| w.created[&format!("$i{i}")].clone())
        .collect();
    (doc, ids)
}

struct Fx {
    _d: tempfile::TempDir,
    _files: tempfile::TempDir,
    r: Rdy,
    project_doc: String,
}

/// A project with one local ruleset and one `cited:lib` link that pins two rules of a delivered
/// doc and one rule whose doc was not delivered (a standalone instruction).
fn fixture() -> Fx {
    let d = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&d.path().join("p"), "rdy-standard").unwrap();
    let lib = RepoId([9; 16]);
    let w = write(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d",
             "fields": {"title": "Guide", "doc_type": "overview"}},
            {"op": "create", "type": "repo_link", "id": "$lib", "parent": "$d",
             "fields": {"alias": "lib", "repo": lib.to_string(), "profile": "pf-AGNT1"}}
        ]),
    );
    land(&mut r, "seed");
    let link = w.created["$lib"].clone();
    let (project_doc, _) = local_rules(
        &mut r,
        "project-rules",
        &[
            ("Project rule one.", &["all"]),
            ("Project rule two.", &["area:billing", "act:write"]),
        ],
    );
    let cited = [
        blk("d-KBXDC", "doc", None, "", vec![("title", s("Lib rules"))]),
        blk(
            "D-KBXWH",
            "decision",
            None,
            "",
            vec![("statement", s("Because."))],
        ),
        rule(
            "ai-KBX01",
            "d-KBXDC",
            "Cited rule one.",
            &["all"],
            "D-KBXWH",
        ),
        rule(
            "ai-KBX02",
            "d-KBXDC",
            "Cited rule two.",
            &["type:decision", "act:decide"],
            "D-KBXWH",
        ),
        rule(
            "ai-KBX09",
            "d-SNG1E",
            "Standalone rule.",
            &["all"],
            "D-KBXWH",
        ),
    ];
    let source = ForeignSource::Link {
        link: link.clone(),
        site: "hub.example".into(),
        at_ms: 1_760_000_000_000,
    };
    let file = stream(
        files.path(),
        "c1",
        lib,
        "pf-AGNT1",
        &cited.iter().collect::<Vec<_>>(),
    );
    take_delivery(&mut r, &file, &source, None).unwrap();
    write(
        &mut r,
        "pin-lib",
        json!([{"op": "update", "id": link,
                "fields": {"title":
                    "In force: {{lib:ai-KBX01}} {{lib:ai-KBX02}} {{lib:ai-KBX09}}"}}]),
    );
    land(&mut r, "pin-lib");
    Fx {
        _d: d,
        _files: files,
        r,
        project_doc,
    }
}

fn entry<'a>(inv: &'a Inventory, handle: &str) -> &'a InventoryEntry {
    inv.entries()
        .iter()
        .find(|e| e.handle == handle)
        .unwrap_or_else(|| {
            panic!(
                "{handle} in {:?}",
                inv.entries().iter().map(|e| &e.handle).collect::<Vec<_>>()
            )
        })
}

#[test]
fn r6204_inventory_covers_all_layers_and_twelve_builtins() {
    // the built-in guide: all twelve compiled rulesets, in catalogue order
    let builtins = instructions::builtin_inventory().unwrap();
    assert_eq!(embedded_guide::RULESETS.len(), 12);
    assert_eq!(builtins.entries().len(), 12);
    let mut valued = 0;
    for (set, e) in embedded_guide::RULESETS.iter().zip(builtins.entries()) {
        assert_eq!(e.handle, format!("rdy:{}", set.name));
        assert_eq!(e.layer, Layer::Rdy);
        assert_eq!(e.required, set.required);
        // the nine tool owners have values; the other three have none
        assert_eq!(e.valued, kungfu::owner(set.name).is_some(), "{}", set.name);
        valued += usize::from(e.valued);
        assert_eq!(
            e.rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            set.rows.iter().map(|r| r.id).collect::<Vec<_>>()
        );
        for (row, src) in e.rows.iter().zip(set.rows) {
            // the digest is of the source text: the value line is never part of it
            assert_eq!(row.digest, sha_hex(src.text.as_bytes()), "{}", src.id);
            assert!(row.selectors.is_empty());
        }
        let t = RulesetText::builtin(set.name).unwrap();
        assert_eq!(t.handle, e.handle);
        assert_eq!(
            t.rows,
            set.rows
                .iter()
                .map(|r| (r.id.to_string(), r.text.to_string()))
                .collect::<Vec<_>>()
        );
        assert!(
            t.rows.iter().all(|(_, x)| !x.contains("pass kungfu:")),
            "{}: the delivered line stays out of the source text",
            set.name
        );
    }
    assert_eq!(valued, 9);
    let non_owners: Vec<&str> = builtins
        .entries()
        .iter()
        .filter(|e| !e.valued)
        .map(|e| e.handle.as_str())
        .collect();
    assert_eq!(
        non_owners,
        ["rdy:as-built", "rdy:diagrams", "rdy:troubleshoot"]
    );
    assert!(RulesetText::builtin("no-such-ruleset").is_none());

    let fx = fixture();
    let state = fx.r.read();
    // the project's own rulesets, as project and as person: distinct handles for one doc
    let project = instructions::inventory(&state, Layer::Project).unwrap();
    let person = instructions::inventory(&state, Layer::Person).unwrap();
    let ph = format!("project:{}", fx.project_doc);
    let mh = format!("person:{}", fx.project_doc);
    let pe = entry(&project, &ph);
    let me = entry(&person, &mh);
    assert_ne!(pe.handle, me.handle);
    assert_eq!(pe.layer, Layer::Project);
    assert_eq!(me.layer, Layer::Person);
    assert!(pe.valued && me.valued && !pe.required);
    assert_eq!(pe.rows, me.rows);
    assert_ne!(
        pe.digest, me.digest,
        "the handle is part of the ruleset digest"
    );
    assert_eq!(
        pe.rows
            .iter()
            .map(|r| r.selectors.clone())
            .collect::<Vec<_>>(),
        vec![
            vec!["all".to_string()],
            vec!["area:billing".to_string(), "act:write".to_string()]
        ]
    );
    assert_eq!(pe.rows[0].digest, sha_hex(b"Project rule one."));
    assert_eq!(pe.rows[1].digest, sha_hex(b"Project rule two."));
    // the inventory's rulesets are the collector's menu, in the same order
    let menu = instructions::collect(&state, Layer::Project, &LoadRequest::default()).unwrap();
    let menu_json = serde_json::to_value(&menu).unwrap();
    let menu_ids: Vec<String> = menu_json["menu"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        project
            .entries()
            .iter()
            .map(|e| e.handle.clone())
            .collect::<Vec<_>>(),
        menu_ids
    );
    // the same rows under two handles give two values
    let sv = SessionValues::open_with(&fx.r.root().join(".rdy"), &fixed(3)).unwrap();
    let rows = [("ai-X", "Same text.")];
    assert_ne!(
        sv.value(&caller(AGENT, None), &text(&ph, &rows)),
        sv.value(&caller(AGENT, None), &text(&mh, &rows))
    );

    // the cited layer: the delivered doc's rules, and the standalone rule with no value
    let cited = instructions::cited_inventory(&state).unwrap();
    let doc = entry(&cited, "cited:lib:d-KBXDC");
    assert_eq!(doc.layer, Layer::Cited("lib".into()));
    assert!(doc.valued);
    assert_eq!(
        doc.rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["ai-KBX01", "ai-KBX02"]
    );
    assert_eq!(
        doc.rows[1].selectors,
        ["type:decision".to_string(), "act:decide".to_string()]
    );
    assert_eq!(doc.rows[1].digest, sha_hex(b"Cited rule two."));
    let lone = entry(&cited, "cited:lib:d-SNG1E");
    assert!(
        !lone.valued,
        "a standalone instruction has no ruleset value"
    );
    assert_eq!(lone.rows[0].id, "ai-KBX09");

    // the merge keeps layer order and each source's order
    let all = Inventory::merge(
        vec![
            person.clone(),
            cited.clone(),
            project.clone(),
            builtins.clone(),
        ],
        &BOUNDS,
    )
    .unwrap();
    let layers: Vec<u8> = all.entries().iter().map(|e| e.layer.precedence()).collect();
    assert!(layers.windows(2).all(|w| w[0] <= w[1]), "{layers:?}");
    let handles: Vec<&str> = all.entries().iter().map(|e| e.handle.as_str()).collect();
    let mut expect: Vec<String> = builtins
        .entries()
        .iter()
        .map(|e| e.handle.clone())
        .collect();
    expect.extend(cited.entries().iter().map(|e| e.handle.clone()));
    expect.extend(project.entries().iter().map(|e| e.handle.clone()));
    expect.extend(person.entries().iter().map(|e| e.handle.clone()));
    assert_eq!(handles, expect);
    assert_eq!(
        Inventory::merge(vec![project.clone(), project.clone()], &BOUNDS)
            .unwrap_err()
            .code,
        "E_INTERNAL",
        "two sources of one layer are a host error"
    );

    // no instruction text in the inventory, only ids, selectors and digests
    let json = serde_json::to_string(&all).unwrap();
    for body in [
        "Project rule one.",
        "Project rule two.",
        "Cited rule one.",
        "Cited rule two.",
        "Standalone rule.",
        embedded_guide::RULESETS[1].rows[0].text,
    ] {
        assert!(!json.contains(body), "{body} leaked");
    }
    assert!(json.contains("area:billing") && json.contains(&pe.rows[1].digest));
    let back: Inventory = serde_json::from_str(&json).unwrap();
    assert_eq!(back, all);
    assert_eq!(instructions::json_len(&all), json.len() as u64);
}

#[test]
fn r6204_secret_creation_is_private_and_race_safe() {
    let (_t, rdy) = bare();
    let calls = AtomicUsize::new(0);
    let gate = Barrier::new(2);
    let both = |n: u8| {
        let calls = &calls;
        let gate = &gate;
        let rdy = &rdy;
        move || {
            SessionValues::open_with(rdy, &|buf: &mut [u8]| {
                calls.fetch_add(1, Ordering::SeqCst);
                // both opens saw no secret before either makes one
                gate.wait();
                buf.fill(n);
                Ok(())
            })
        }
    };
    let (a, b) = std::thread::scope(|sc| {
        let a = sc.spawn(both(1));
        let b = sc.spawn(both(2));
        (a.join().unwrap().unwrap(), b.join().unwrap().unwrap())
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let bytes = fs::read(secret_path(&rdy)).unwrap();
    assert!(bytes == [1u8; 32] || bytes == [2u8; 32], "{bytes:?}");
    let r = text("rdy:write", &[("ai-AAAAA", "Write rules.\n")]);
    let c = caller(AGENT, Some("r-1"));
    // the loser read the winner's secret
    assert_eq!(a.value(&c, &r), b.value(&c, &r));
    assert_eq!(a.value(&c, &r), reference(&bytes, &c, &r));
    // a later open never makes a new secret and never replaces the one there
    let later = SessionValues::open_with(&rdy, &never).unwrap();
    assert_eq!(later.value(&c, &r), a.value(&c, &r));
    assert_eq!(fs::read(secret_path(&rdy)).unwrap(), bytes);
    // private: the run directory, the secret and its lock file
    let run = pio::open_dir(&rdy.join("run")).unwrap();
    let p = pio::privacy(&run).unwrap();
    assert!(p.mine && p.private);
    for name in [SECRET_NAME, SECRET_LOCK_NAME] {
        let f = File::open(rdy.join("run").join(name)).unwrap();
        let p = pio::privacy(&f).unwrap();
        assert!(p.mine && p.private, "{name}");
    }
    #[cfg(unix)]
    {
        let meta = fs::metadata(secret_path(&rdy)).unwrap();
        assert_eq!(pio::mode_of(&meta) & 0o777, 0o600);
    }

    // a real project: the secret stays outside the store, its dump and its clone
    let d = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&d.path().join("p"), "rdy-standard").unwrap();
    local_rules(&mut r, "rules", &[("A rule.", &["all"])]);
    let dot = r.root().join(".rdy");
    SessionValues::open_with(&dot, &fixed(0x5a)).unwrap();
    let secret = fs::read(dot.join("run").join(SECRET_NAME)).unwrap();
    assert_eq!(secret, [0x5au8; 32]);
    let dump = d.path().join("p.rdydump");
    r.read().dump(&dump).unwrap();
    let dumped = fs::read(&dump).unwrap();
    assert!(
        !dumped.windows(SECRET_BYTES).any(|w| w == secret.as_slice()),
        "the dump holds no secret"
    );
    let cloned = d.path().join("c");
    rdy_engine::clone::clone(
        rdy_engine::clone::CloneSource::State(&r.read()),
        &cloned,
        false,
    )
    .unwrap();
    assert!(!cloned.join(".rdy").join("run").join(SECRET_NAME).exists());
    let from_dump = d.path().join("cd");
    rdy_engine::clone::clone(
        rdy_engine::clone::CloneSource::File(&dump),
        &from_dump,
        false,
    )
    .unwrap();
    assert!(
        !from_dump
            .join(".rdy")
            .join("run")
            .join(SECRET_NAME)
            .exists()
    );
    r.close().unwrap();
    // the store's files never hold the secret either
    let mut stack = vec![dot.clone()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if p == dot.join("run") {
                continue;
            }
            let ty = e.file_type().unwrap();
            if ty.is_dir() {
                stack.push(p);
            } else if ty.is_file() {
                let bytes = fs::read(&p).unwrap();
                assert!(
                    !bytes.windows(SECRET_BYTES).any(|w| w == secret.as_slice()),
                    "{} holds the secret",
                    p.display()
                );
            }
        }
    }
}

#[test]
fn r6204_bad_secret_is_a_bounded_error() {
    let run_of = |rdy: &Path| {
        let run = rdy.join("run");
        pio::create_private_dir(&run).unwrap();
        run
    };
    let private_file = |path: &Path, bytes: &[u8]| {
        let mut o = fs::OpenOptions::new();
        o.write(true).create_new(true);
        let mut f = pio::open_no_follow(pio::private_file(&mut o), path).unwrap();
        pio::make_private_file(&f).unwrap();
        io::Write::write_all(&mut f, bytes).unwrap();
    };
    // wrong lengths: refused, and never replaced
    for len in [0usize, 31, 33, 4096] {
        let (_t, rdy) = bare();
        let run = run_of(&rdy);
        let bytes = vec![0x11u8; len];
        private_file(&run.join(SECRET_NAME), &bytes);
        let e = SessionValues::open_with(&rdy, &fixed(1)).unwrap_err();
        assert_secret_refusal(&e, &format!("{len} bytes"));
        assert_eq!(fs::read(run.join(SECRET_NAME)).unwrap(), bytes);
    }
    // a directory where the secret belongs
    {
        let (_t, rdy) = bare();
        let run = run_of(&rdy);
        pio::create_private_dir(&run.join(SECRET_NAME)).unwrap();
        let e = SessionValues::open_with(&rdy, &fixed(1)).unwrap_err();
        assert_secret_refusal(&e, "directory");
        assert!(run.join(SECRET_NAME).is_dir());
    }
    // the random source fails: the same refusal, and nothing is left behind
    {
        let (_t, rdy) = bare();
        let failing = |_: &mut [u8]| -> io::Result<()> {
            Err(io::Error::other("no entropy: 0123456789abcdef"))
        };
        let e = SessionValues::open_with(&rdy, &failing).unwrap_err();
        assert_secret_refusal(&e, "random source");
        assert!(!secret_path(&rdy).exists());
        assert!(!e.message.contains("entropy") && !e.fix.contains("entropy"));
        // the next open with a working source makes the secret
        SessionValues::open_with(&rdy, &fixed(4)).unwrap();
        assert_eq!(fs::read(secret_path(&rdy)).unwrap(), [4u8; 32]);
    }
    #[cfg(unix)]
    {
        // a link to a good secret elsewhere is never followed
        let (t, rdy) = bare();
        let run = run_of(&rdy);
        let elsewhere = t.path().join("elsewhere");
        private_file(&elsewhere, &[0x22; 32]);
        pio::symlink(&elsewhere, run.join(SECRET_NAME)).unwrap();
        let e = SessionValues::open_with(&rdy, &fixed(1)).unwrap_err();
        assert_secret_refusal(&e, "link");
        assert!(
            fs::symlink_metadata(run.join(SECRET_NAME))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&elsewhere).unwrap(), [0x22; 32]);

        // public permissions
        let (_t, rdy) = bare();
        let run = run_of(&rdy);
        private_file(&run.join(SECRET_NAME), &[0x33; 32]);
        pio::set_mode(&run.join(SECRET_NAME), 0o644).unwrap();
        let e = SessionValues::open_with(&rdy, &fixed(1)).unwrap_err();
        assert_secret_refusal(&e, "permissions");
        assert_eq!(fs::read(run.join(SECRET_NAME)).unwrap(), [0x33; 32]);

        // unreadable
        let (_t, rdy) = bare();
        let run = run_of(&rdy);
        private_file(&run.join(SECRET_NAME), &[0x44; 32]);
        pio::set_mode(&run.join(SECRET_NAME), 0o000).unwrap();
        let e = SessionValues::open_with(&rdy, &fixed(1)).unwrap_err();
        assert_secret_refusal(&e, "unreadable");
        pio::set_mode(&run.join(SECRET_NAME), 0o600).unwrap();
        assert_eq!(fs::read(run.join(SECRET_NAME)).unwrap(), [0x44; 32]);

        // a run directory others can read
        let (_t, rdy) = bare();
        let run = run_of(&rdy);
        pio::set_mode(&run, 0o755).unwrap();
        let e = SessionValues::open_with(&rdy, &fixed(1)).unwrap_err();
        assert_secret_refusal(&e, "public run directory");
        assert!(!run.join(SECRET_NAME).exists());
    }
    // no .rdy directory at all
    let t = tempfile::tempdir().unwrap();
    let e = SessionValues::open_with(&t.path().join(".rdy"), &fixed(1)).unwrap_err();
    assert_secret_refusal(&e, "no project directory");
}

#[test]
fn r6204_inventory_limits_reuse_instruction_bounds() {
    // the existing instruction bounds, unchanged
    assert_eq!(
        BOUNDS,
        Bounds {
            visits: 100_000,
            rulesets: 10_000,
            load_ids: 1_024,
            load_id_bytes: 256,
            selectors: 1_024,
            selector_bytes: 256,
            reply_bytes: 16_777_216,
        }
    );
    let d = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&d.path().join("p"), "rdy-standard").unwrap();
    local_rules(
        &mut r,
        "first",
        &[
            ("One.", &["all", "area:aaaaaaaa"]),
            ("Two.", &["type:decision"]),
        ],
    );
    local_rules(
        &mut r,
        "second",
        &[("Three.", &["act:write", "act:review"])],
    );
    let state = r.read();
    let whole = instructions::inventory(&state, Layer::Project).unwrap();
    assert_eq!(whole.entries().len(), 2);
    let n_blocks = state.materialized(&Scope::Canon).unwrap().len();
    // each bound refuses the inventory exactly as it refuses the collector, with nothing kept
    let cases = [
        (
            "visits",
            Bounds {
                visits: n_blocks - 1,
                ..BOUNDS
            },
        ),
        (
            "visits, far under",
            Bounds {
                visits: 3,
                ..BOUNDS
            },
        ),
        (
            "rulesets",
            Bounds {
                rulesets: 1,
                ..BOUNDS
            },
        ),
        (
            "selectors",
            Bounds {
                selectors: 1,
                ..BOUNDS
            },
        ),
        (
            "selector bytes",
            Bounds {
                selector_bytes: 12,
                ..BOUNDS
            },
        ),
    ];
    let load = LoadRequest::default();
    for (name, b) in &cases {
        let inv = instructions::inventory_with(&state, Layer::Project, b).unwrap_err();
        let col = instructions::collect_with(&state, Layer::Project, &load, b).unwrap_err();
        assert_eq!(inv.code, "E_LIMIT", "{name}");
        assert_eq!(
            (inv.code, &inv.message, &inv.fix),
            (col.code, &col.message, &col.fix),
            "{name}"
        );
        assert_eq!(inv.fix, instructions::LIMIT_FIX);
    }
    // the reply-byte bound counts the inventory's own JSON, exactly
    let n = instructions::json_len(&whole);
    let at = Bounds {
        reply_bytes: n,
        ..BOUNDS
    };
    assert_eq!(
        instructions::inventory_with(&state, Layer::Project, &at).unwrap(),
        whole
    );
    let under = Bounds {
        reply_bytes: n - 1,
        ..BOUNDS
    };
    let e = instructions::inventory_with(&state, Layer::Project, &under).unwrap_err();
    assert_eq!(e.code, "E_LIMIT");
    assert_eq!(
        e.message,
        format!(
            "instructions exceed {} bytes of reply JSON (found {n})",
            n - 1
        )
    );
    // a bound far under the first entry still reports the whole count
    let tiny = Bounds {
        reply_bytes: 16,
        ..BOUNDS
    };
    let e = instructions::inventory_with(&state, Layer::Project, &tiny).unwrap_err();
    assert_eq!(
        e.message,
        format!("instructions exceed 16 bytes of reply JSON (found {n})")
    );
    // the built-in inventory and a merge are bounded the same way
    let builtins = instructions::builtin_inventory().unwrap();
    let bn = instructions::json_len(&builtins);
    assert_eq!(
        instructions::builtin_inventory_with(&Bounds {
            reply_bytes: bn,
            ..BOUNDS
        })
        .unwrap(),
        builtins
    );
    let e = instructions::builtin_inventory_with(&Bounds {
        reply_bytes: bn - 1,
        ..BOUNDS
    })
    .unwrap_err();
    assert_eq!(
        e.message,
        format!(
            "instructions exceed {} bytes of reply JSON (found {bn})",
            bn - 1
        )
    );
    let merged = Inventory::merge(vec![builtins.clone(), whole.clone()], &BOUNDS).unwrap();
    let mn = instructions::json_len(&merged);
    let e = Inventory::merge(
        vec![builtins.clone(), whole.clone()],
        &Bounds {
            reply_bytes: mn - 1,
            ..BOUNDS
        },
    )
    .unwrap_err();
    assert_eq!(
        e.message,
        format!(
            "instructions exceed {} bytes of reply JSON (found {mn})",
            mn - 1
        )
    );
    // the cited inventory of a project with no link is empty, under any bound
    assert!(
        instructions::cited_inventory_with(&state, &tiny)
            .unwrap()
            .entries()
            .is_empty()
    );
    // the rdy layer is never a stored source
    assert_eq!(
        instructions::inventory(&state, Layer::Rdy)
            .unwrap_err()
            .code,
        "E_INTERNAL"
    );
    // the request bounds stay the load parser's
    let many: Vec<String> = (0..1025).map(|i| format!("rdy:r{i}")).collect();
    assert_eq!(
        LoadRequest::parse(&many).unwrap_err().message,
        "instructions exceed 1024 load ids (found 1025)"
    );
    let long = vec![format!("rdy:{}", "a".repeat(253))];
    assert_eq!(
        LoadRequest::parse(&long).unwrap_err().message,
        "instructions exceed 256 bytes in one load id (found 257)"
    );
    drop(state);
    r.close().unwrap();
}

#[test]
fn r6204_static_delivery_is_unchanged_before_wiring() {
    // the source rows hold no value: a value line is added at delivery, for the caller
    let load = LoadRequest::default().with_full(true);
    let before = serde_json::to_value(instructions::builtin(&load).unwrap()).unwrap();
    // making a project secret changes no source byte
    let (_t, rdy) = bare();
    let sv = SessionValues::open_with(&rdy, &fixed(9)).unwrap();
    let after = serde_json::to_value(instructions::builtin(&load).unwrap()).unwrap();
    assert_eq!(before, after);
    assert_eq!(kungfu::owners().len(), 9);
    let rows = before["instructions"].as_array().unwrap();
    let who = caller(AGENT, None);
    let delivered =
        instructions::deliver_valued(None, &load, &who, Some(&crate::kungfu::NoPerson), &sv)
            .unwrap();
    let valued = serde_json::to_value(&delivered.reply).unwrap();
    let valued = valued["instructions"].as_array().unwrap();
    for set in embedded_guide::RULESETS {
        let handle = format!("rdy:{}", set.name);
        let mine: Vec<&Value> = rows.iter().filter(|r| r["ruleset"] == handle).collect();
        assert_eq!(mine.len(), set.rows.len(), "{handle}");
        for (row, src) in mine.iter().zip(set.rows) {
            assert_eq!(row["text"], src.text, "{handle}: the source row");
        }
        let out: Vec<&Value> = valued.iter().filter(|r| r["ruleset"] == handle).collect();
        let last = out.last().unwrap()["text"].as_str().unwrap();
        let raw = set.rows.last().unwrap().text;
        match kungfu::owner(set.name) {
            Some(o) => {
                // the session value and its line, in the base's words
                let session = sv.value(&who, &RulesetText::builtin(set.name).unwrap());
                assert_eq!(last, o.delivered(raw, &session), "{handle}");
            }
            None => assert_eq!(last, raw, "{handle} gets no line"),
        }
        for (row, src) in out.iter().zip(set.rows).take(set.rows.len() - 1) {
            assert_eq!(row["text"], src.text);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// r65010 (D-CDC9J "Pairing" and "Compaction (stage 2)", D-FPHWP): the harness session pairing
// ---------------------------------------------------------------------------------------------

/// A registry whose clock a test moves.
fn clocked() -> (
    rdy_engine::kungfu_session::SessionRegistry,
    std::sync::Arc<std::sync::Mutex<std::time::Instant>>,
) {
    let at = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let clock = std::sync::Arc::clone(&at);
    let reg =
        rdy_engine::kungfu_session::SessionRegistry::with_clock(std::sync::Arc::new(move || {
            *clock.lock().unwrap()
        }));
    (reg, at)
}

/// r65010: `retire` of a paired harness session removes that caller's delivered and warned
/// marks, so its next `rdy_instructions` is a full delivery, as for a session that never loaded
/// the ruleset. Another caller's marks stay, the pairing stays, and an unknown id does nothing.
#[test]
fn r65010_compact_retires_the_paired_values() {
    let (reg, _at) = clocked();
    let me = caller(AGENT, Some("r1"));
    let other = caller("agent:other", Some("r2"));
    let (write, claims) = ("rdy:write", "rdy:claims");
    reg.pair("h1", &me);
    assert_eq!(reg.paired("h1"), Some(me.clone()));
    for who in [&me, &other] {
        reg.mark_delivered(who, write, "kf-aaaaaaaa");
        assert!(reg.mark_warned(who, claims), "the first warning goes out");
        assert!(reg.was_held(who, write));
        assert!(!reg.warning_due(who, claims));
    }
    let none = BTreeSet::new();
    assert!(reg.holds_value(&me, "kf-aaaaaaaa", &none));

    assert!(reg.retire("h1"), "a paired id retires");
    // the paired caller holds nothing: a full delivery and a fresh warning are due
    assert!(!reg.was_held(&me, write));
    assert_eq!(reg.last_value(&me, write), None);
    assert!(!reg.holds_value(&me, "kf-aaaaaaaa", &none));
    assert!(reg.warning_due(&me, claims));
    // the next delivery marks the ruleset held again
    reg.mark_delivered(&me, write, "kf-cccccccc");
    assert!(reg.was_held(&me, write));
    assert_eq!(reg.last_value(&me, write).as_deref(), Some("kf-cccccccc"));
    // another caller's marks do not change
    assert!(reg.was_held(&other, write));
    assert_eq!(
        reg.last_value(&other, write).as_deref(),
        Some("kf-aaaaaaaa")
    );
    assert!(!reg.warning_due(&other, claims));
    // the pairing outlives the retire: the same session goes on after a compaction
    assert_eq!(reg.paired("h1"), Some(me.clone()));
    // an unknown id does nothing
    let (sessions, handles) = (reg.sessions(), reg.handles());
    assert!(!reg.retire("h-unknown"));
    assert_eq!((reg.sessions(), reg.handles()), (sessions, handles));
    assert!(reg.was_held(&me, write));
}

/// r65010: a later claim of the same harness session id moves the pairing to the later caller,
/// so a retire reaches only that caller. A pairing lives as long as the session's other values.
#[test]
fn r65010_a_later_claim_moves_the_pairing() {
    use rdy_engine::kungfu_session::SESSION_IDLE;
    let (reg, at) = clocked();
    let first = caller(AGENT, Some("r1"));
    let second = caller(AGENT, Some("r2"));
    let write = "rdy:write";
    reg.pair("h1", &first);
    reg.mark_delivered(&first, write, "kf-aaaaaaaa");
    reg.mark_delivered(&second, write, "kf-bbbbbbbb");
    reg.pair("h1", &second);
    assert_eq!(reg.paired("h1"), Some(second.clone()));
    assert!(reg.retire("h1"));
    assert!(!reg.was_held(&second, write), "the later claim retires");
    assert!(
        reg.was_held(&first, write),
        "the earlier claim keeps its marks"
    );
    // claiming it again changes nothing; another id pairs on its own
    reg.pair("h1", &second);
    reg.pair("h2", &first);
    assert_eq!(reg.paired("h1"), Some(second.clone()));
    assert_eq!(reg.paired("h2"), Some(first.clone()));
    assert_eq!(reg.paired("h3"), None);

    // the pairing lives while its session's values live, and goes with them
    let base = *at.lock().unwrap();
    *at.lock().unwrap() = base + SESSION_IDLE / 2;
    reg.mark_delivered(&first, write, "kf-dddddddd");
    *at.lock().unwrap() = base + SESSION_IDLE;
    assert_eq!(
        reg.paired("h2"),
        Some(first.clone()),
        "its session is in use"
    );
    assert_eq!(reg.paired("h1"), None, "idle for the session idle time");
    assert!(!reg.retire("h1"));
    *at.lock().unwrap() = base + SESSION_IDLE * 2;
    assert_eq!(reg.paired("h2"), None);
}

// ---------------------------------------------------------------------------------------------
// r65013 (D-CDC9J "Coverage (stage 3)", "An unpaired session" and "Selector forms"): the
// `path:` and `command:` selectors and the coverage query of one tool call
// ---------------------------------------------------------------------------------------------

/// A project with one landed ruleset for each `(name, selector)`, and each ruleset's handle.
fn selected(sets: &[(&str, &str)]) -> (tempfile::TempDir, Rdy, Vec<String>) {
    let d = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&d.path().join("p"), "rdy-standard").unwrap();
    let w = write(
        &mut r,
        "rules",
        json!([
            {"op": "create", "type": "doc", "id": "$d",
             "fields": {"title": "Decisions", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d",
             "fields": {"title": "Reasons"}}
        ]),
    );
    let reason = r
        .decide(
            &writer(),
            "rules",
            DecisionInput {
                parent: w.created["$s"].clone(),
                statement: "The rules are decided".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .created["$decision"]
        .clone();
    let mut ops = vec![];
    for (i, (name, selector)) in sets.iter().enumerate() {
        ops.push(
            json!({"op": "create", "type": "doc", "id": format!("$d{i}"),
            "fields": {"name": name, "title": name, "doc_type": "page"}}),
        );
        ops.push(
            json!({"op": "create", "type": "instruction", "id": format!("$i{i}"),
            "parent": format!("$d{i}"), "fields": {"applies_to": [selector]},
            "body": "Keep it tidy.", "links": {"decided_by": [{"target": reason}]}}),
        );
    }
    let w = write(&mut r, "rules", Value::Array(ops));
    common::answer_open_items(&mut r, &writer(), "rules");
    land(&mut r, "rules");
    let handles = (0..sets.len())
        .map(|i| format!("project:{}", w.created[&format!("$d{i}")]))
        .collect();
    (d, r, handles)
}

/// The names of `sets` whose ruleset covers `input` in `inv`.
fn covered_names<'a>(
    inv: &Inventory,
    sets: &[(&'a str, &str)],
    handles: &[String],
    input: &ToolInput,
) -> Vec<&'a str> {
    let got = covering_tool(inv, input);
    sets.iter()
        .zip(handles)
        .filter(|(_, h)| got.contains(*h))
        .map(|((name, _), _)| *name)
        .collect()
}

/// r65013: `*` and `?` stay inside one segment, `**` spans segments, matching is case-sensitive,
/// a path is relative to the project root or to the registered worktree that holds it, and a
/// path outside them matches nothing.
#[test]
fn r65013_path_glob_rules() {
    let sets = [
        ("star", "path:src/*.rs"),
        ("one", "path:src/?.rs"),
        ("deep", "path:docs/**/*.md"),
        ("case", "path:README.md"),
        ("all-of", "path:**"),
    ];
    let (d, r, handles) = selected(&sets);
    let root = fs::canonicalize(d.path().join("p")).unwrap();
    let outside = fs::canonicalize(d.path()).unwrap().join("other");
    // two registered worktrees, one outside the project and one inside it
    let away = fs::canonicalize(d.path()).unwrap().join("away");
    let inner = root.join("trees").join("inner");
    for (name, dir) in [("away", &away), ("inner", &inner)] {
        fs::create_dir_all(dir).unwrap();
        let state = root.join(".rdy/worktrees").join(name);
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("dir.txt"), format!("{}\n", dir.display())).unwrap();
        fs::write(
            dir.join(".rdy-worktree"),
            serde_json::to_string(&json!({"project": root, "name": name})).unwrap(),
        )
        .unwrap();
    }
    let inv = instructions::inventory(&r.read(), Layer::Project).unwrap();
    let of = |path: PathBuf| {
        let input = ToolInput::read(&root, &[path.display().to_string()], None);
        covered_names(&inv, &sets, &handles, &input)
    };
    assert_eq!(of(root.join("src/a.rs")), ["star", "one", "all-of"]);
    assert_eq!(of(root.join("src/ab.rs")), ["star", "all-of"]);
    assert_eq!(of(root.join("src/x/a.rs")), ["all-of"], "one segment");
    assert_eq!(of(root.join("docs/g.md")), ["deep", "all-of"], "no segment");
    assert_eq!(of(root.join("docs/a/b/g.md")), ["deep", "all-of"]);
    assert_eq!(of(root.join("README.md")), ["case", "all-of"]);
    assert_eq!(of(root.join("readme.md")), ["all-of"], "case-sensitive");
    assert_eq!(of(root.join("Src/a.rs")), ["all-of"], "case-sensitive");
    // outside the root: nothing, not even `**`; the root itself is no file
    assert!(of(outside.join("src/a.rs")).is_empty());
    assert!(of(root.clone()).is_empty());
    // relative to the worktree that holds the file
    assert_eq!(of(away.join("src/a.rs")), ["star", "one", "all-of"]);
    assert_eq!(of(inner.join("src/a.rs")), ["star", "one", "all-of"]);
    // a path that is not absolute names no file
    let input = ToolInput::read(&root, &["src/a.rs".to_string()], None);
    assert!(covering_tool(&inv, &input).is_empty());
    // any one path of a call is enough
    let input = ToolInput::read(
        &root,
        &[
            outside.join("x").display().to_string(),
            root.join("README.md").display().to_string(),
        ],
        None,
    );
    assert_eq!(
        covered_names(&inv, &sets, &handles, &input),
        ["case", "all-of"]
    );
}

/// r65013: `command:<words>` matches a command whose first words are those words, once
/// whitespace is collapsed and leading `NAME=value` assignments are dropped; the line is split
/// on `;`, `&&`, `||`, `|` and line breaks, each part is checked, and nothing is parsed further.
#[test]
fn r65013_command_words_rules() {
    let sets = [
        ("push", "command:  git   push "),
        ("cargo", "command:cargo"),
    ];
    let (d, r, handles) = selected(&sets);
    let root = d.path().join("p");
    let inv = instructions::inventory(&r.read(), Layer::Project).unwrap();
    let of = |line: &str| {
        let input = ToolInput::read(&root, &[], Some(line));
        covered_names(&inv, &sets, &handles, &input)
    };
    for line in [
        "git push",
        "git push origin main",
        "  git \t  push  ",
        "A=1 B_2=x git push",
        "_X= git push",
        "cd x && git push",
        "true; git push",
        "false || git push",
        "echo | git push",
        "echo a|git push",
        "echo a&&git push",
        "echo\ngit push",
        "echo\r\ngit push\r\n",
        // no further parse: a quoted separator still splits
        "echo \"a; git push now\"",
    ] {
        assert_eq!(of(line), ["push"], "{line:?}");
    }
    assert_eq!(of("cargo test && git push"), ["push", "cargo"]);
    for line in [
        "",
        "git",
        "git pushx",
        "git -C x push",
        "Git push",
        "echo git push",
        "env git push",
        "1A=2 git push",
        "A-B=2 git push",
        "(git push)",
        "echo $(git push)",
        "sh -c 'git push'",
        "true & git push",
        "git\npush",
    ] {
        assert!(of(line).is_empty(), "{line:?}");
    }
}

/// r65013: the coverage query of a paired harness session gives each covering ruleset it does
/// not hold; its note goes out once per session, shared with the `rdy_*` call path's warning
/// mark, and every miss counts as `not_loaded`. An unpaired session gets no answer, and a query
/// that only looks changes nothing.
#[test]
fn r65013_the_tool_query_notes_each_ruleset_once() {
    let sets = [("src", "path:src/**"), ("push", "command:git push")];
    let (d, r, handles) = selected(&sets);
    let root = fs::canonicalize(d.path().join("p")).unwrap();
    let engine =
        Local::new(r).with_person_host(std::sync::Arc::new(Alone(d.path().join("no-meta"))));
    let registry = engine.instruction_sessions().unwrap();
    let recorder = Recorder::detached(&root.join(".rdy"), Hooks::default()).unwrap();
    let me = caller(AGENT, Some("r1"));
    let edit = ToolInput::read(&root, &[root.join("src/a.rs").display().to_string()], None);
    assert!(
        uncovered(&engine, "h1", &edit).unwrap().is_none(),
        "unpaired"
    );
    registry.pair("h1", &me);
    let src = &handles[0];
    let note = format!(
        "rdy: the ruleset {src} covers this action and has not been loaded. Call rdy_instructions {{load: [\"{src}\"]}} and read it."
    );
    // looking marks nothing and counts nothing
    let found = uncovered(&engine, "h1", &edit).unwrap().unwrap();
    assert_eq!(found.rulesets(), std::slice::from_ref(src));
    assert_eq!(found.notes(), std::slice::from_ref(&note));
    assert!(registry.warning_due(&me, src));
    assert!(recorder.rows().is_empty());
    let warn = || {
        uncovered(&engine, "h1", &edit)
            .unwrap()
            .unwrap()
            .warn(Some(&recorder))
    };
    assert_eq!(warn(), std::slice::from_ref(&note));
    assert!(warn().is_empty(), "once per session");
    let misses: u64 = recorder
        .rows()
        .iter()
        .filter(|(k, _)| k.ruleset == *src && k.actor == AGENT && k.run.as_deref() == Some("r1"))
        .map(|(_, c)| c.not_loaded)
        .sum();
    assert_eq!(misses, 2, "every miss counts");
    // the rdy call path's mark is the same mark
    let push = ToolInput::read(&root, &[], Some("git push"));
    assert!(registry.mark_warned(&me, &handles[1]));
    let found = uncovered(&engine, "h1", &push).unwrap().unwrap();
    assert_eq!(found.rulesets(), std::slice::from_ref(&handles[1]));
    assert!(found.warn(Some(&recorder)).is_empty());
    // a held ruleset is no miss, and a retire makes the note due again
    registry.mark_delivered(&me, src, "kf-aaaaaaaa");
    let found = uncovered(&engine, "h1", &edit).unwrap().unwrap();
    assert!(found.rulesets().is_empty());
    assert!(found.warn(Some(&recorder)).is_empty());
    assert!(registry.retire("h1"));
    assert_eq!(warn(), [note]);
}

/// A person host whose meta project is missing: this project's layer alone.
struct Alone(PathBuf);

impl rdy_engine::instructions::PersonHost for Alone {
    fn locate(
        &self,
    ) -> Result<rdy_engine::instructions_config::PersonSource, rdy_engine::RdyError> {
        Ok(rdy_engine::instructions_config::PersonSource {
            path: rdy_engine::instructions_config::PersonPath::Default(self.0.clone()),
            origin: None,
            warnings: vec![],
            config_file: None,
        })
    }

    fn fetch(
        &self,
        _meta: &Path,
        _load: &LoadRequest,
        _caller: &Caller,
    ) -> Result<instructions::Contribution, rdy_engine::RdyError> {
        panic!("no person layer is read")
    }
}
