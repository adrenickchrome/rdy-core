//! r6112 (D-CTJF3, D-84QSN, D-QMPD1): a tracking-only write of a canon block is not a citer in
//! the canon form. Its block equals canon's block of the same id in content (without the
//! tracking fields), local pins and foreign pins, so the stale pin it keeps is canon's own:
//! canon's suspect covers it, and no premise shift with canon's side opens. A text, link or pin
//! edit is a citer as before, and an in-flight changer still shifts the write's premise.
use rdy_engine::foreign_delivery::take_delivery;
use rdy_engine::tensions::*;
use rdy_engine::{DecisionInput, Rdy, Scope, WriteRequest, WriteResult};
use rdy_model::foreign::{
    ForeignDerived, ForeignPublication, ForeignSource, ForeignVersion, selection_identity,
};
use rdy_model::{Block, BlockId, EditorialClass, FieldValue, Hash, Justification, RepoId};
use rdy_qa::fixtures::*;
use rdy_qa::tensions::{change_of, has_canon, of_kind, put, upd};
use rdy_store::codec;
use rdy_store::format::baseline_features;
use rdy_store::kinds;
use rdy_store::object_refs::ObjectKey;
use rdy_store::sync_stream::{DeliveryRecord, StreamHeader, StreamRecord, StreamWriter};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

/// A pack whose decisions carry the tracking field `disposition` (trk1).
const TRK_PACK: &str = "\
name: trk
version: \"1\"
extends: rdy-standard
block_types:
  decision:
    prefix: D
    traits: [normative]
    fields:
      disposition: { kind: str }
    tracking: [disposition]
";

fn trk_project() -> (tempfile::TempDir, Rdy) {
    let dir = tempfile::tempdir().unwrap();
    drop(Rdy::init(dir.path(), "rdy-standard").unwrap());
    std::fs::write(dir.path().join(".rdy/packs/trk.yaml"), TRK_PACK).unwrap();
    std::fs::write(dir.path().join(".rdy.yaml"), "pack: trk\n").unwrap();
    let r = Rdy::open(dir.path()).unwrap();
    (dir, r)
}

fn id(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

fn created(w: &WriteResult, name: &str) -> BlockId {
    id(&w.created[name])
}

/// Canon of the trk pack: section `s` with claims C and E, accepted decision D (disposition
/// `M2d1`) that depends on both, then a landing that edits C and E. D keeps its pins of their
/// old content: two canon suspects, no tension.
struct Stale {
    section: BlockId,
    c: BlockId,
    e: BlockId,
    d: BlockId,
}

fn stale() -> (tempfile::TempDir, Rdy, Stale) {
    let (dir, mut r) = trk_project();
    let (_doc, section, c) = seed_doc(&mut r, "seed");
    let e = write(
        &mut r,
        "seed",
        json!([{"op": "create", "type": "claim", "id": "$e", "parent": section, "body": "two"}]),
    )
    .unwrap()
    .created["$e"]
        .clone();
    let d = r
        .decide(
            &writer(),
            "seed",
            DecisionInput {
                parent: section.clone(),
                statement: "Ship weekly".into(),
                depends_on: vec![c.clone(), e.clone()],
                fields: [("disposition".to_string(), json!("M2d1"))]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        )
        .unwrap()
        .created["$decision"]
        .clone();
    land(&mut r, "seed").unwrap();
    let s = Stale {
        section: id(&section),
        c: id(&c),
        e: id(&e),
        d: id(&d),
    };
    put(&mut r, "edit", upd(&s.c, "one, changed"));
    put(&mut r, "edit", upd(&s.e, "two, changed"));
    land(&mut r, "edit").unwrap();
    assert!(of_kind(&r, TensionKind::PremiseShift).is_empty());
    for target in [&s.c, &s.e] {
        assert!(suspect(&r, &s.d, target), "D is a suspect on {target}");
    }
    (dir, r, s)
}

/// Whether canon holds the structural suspect of `block` on `target`.
fn suspect(r: &Rdy, block: &BlockId, target: &BlockId) -> bool {
    r.read()
        .suspects(&Scope::Canon)
        .unwrap()
        .iter()
        .any(|x| x.block == *block && x.target == *target)
}

/// A tracking-only edit of D in view `view`: its disposition only, as an editorial write.
fn track(r: &mut Rdy, view: &str, d: &BlockId, disposition: &str) -> Hash {
    let w = r
        .write(
            &writer(),
            WriteRequest {
                view: view.into(),
                ops: serde_json::from_value(
                    json!([{"op": "update", "id": d.to_string(), "fields": {"disposition": disposition}}]),
                )
                .unwrap(),
                justification: Some(Justification::Editorial {
                    class: EditorialClass::Clarify,
                    reason: "re-sliced".into(),
                }),
                message: String::new(),
            },
        )
        .unwrap_or_else(|e| panic!("track {d}: {e}"));
    change_of(&w)
}

/// `block` in view `view` and in canon.
fn both(r: &Rdy, view: &str, block: &BlockId) -> (Block, Block) {
    let st = r.read();
    let v = st.materialized(&Scope::View(view.into())).unwrap();
    let c = st.materialized(&Scope::Canon).unwrap();
    (v.get(block).unwrap().clone(), c.get(block).unwrap().clone())
}

/// The premise shifts that involve `block` with a change side of `change`.
fn shifts_of(r: &Rdy, change: &Hash, block: &BlockId) -> Vec<Arc<Tension>> {
    of_kind(r, TensionKind::PremiseShift)
        .into_iter()
        .filter(|t| {
            t.sides.contains(&SideRef::Change(*change))
                && t.involved.iter().any(|i| i.block == *block)
        })
        .collect()
}

/// The carried tension set equals a full build, and so does its canon part.
fn same_as_rebuilt(r: &Rdy, step: &str) {
    let st = r.read();
    let carried: Vec<_> = st.tensions().unwrap().iter().cloned().collect();
    let rebuilt: Vec<_> = st.tensions_rebuilt().unwrap().iter().cloned().collect();
    assert_eq!(carried, rebuilt, "{step}");
    let mut canon: Vec<Hash> = st
        .tensions()
        .unwrap()
        .iter()
        .filter(|t| t.sides.iter().all(|s| s.is_standing()))
        .map(|t| t.id)
        .collect();
    canon.sort();
    let mut canon_rebuilt: Vec<Hash> = st
        .canon_tensions_rebuilt()
        .unwrap()
        .iter()
        .map(|t| t.id)
        .collect();
    canon_rebuilt.sort();
    assert_eq!(canon, canon_rebuilt, "{step}");
}

#[test]
fn r6112_tracking_only_citer_keeps_suspect_without_canon_shift() {
    let (_d, mut r, s) = stale();
    let t = track(&mut r, "t", &s.d, "M2d2");
    // the write's block is canon's with another tracking field: content, links and pins alike
    let (mine, canon) = both(&r, "t", &s.d);
    let tracking = r.store().tracking().clone();
    assert_ne!(mine.fields, canon.fields);
    assert_eq!(
        mine.content_hash_with(&tracking),
        canon.content_hash_with(&tracking)
    );
    assert_eq!(mine.links, canon.links);
    assert_eq!(mine.pins, canon.pins);
    assert_eq!(mine.foreign.pins, canon.foreign.pins);
    // no premise shift in any scope; canon's suspects stand, the stale pins kept
    let shifts = of_kind(&r, TensionKind::PremiseShift);
    assert!(shifts.is_empty(), "{shifts:#?}");
    assert!(shifts_of(&r, &t, &s.c).is_empty());
    for target in [&s.c, &s.e] {
        assert!(
            suspect(&r, &s.d, target),
            "D is still a suspect on {target}"
        );
    }
    // the landing form agrees: proposing the write lists no premise shift
    let p = r
        .propose(&writer(), "t", "t", Some(rdy_qa::intake::TEST_SUMMARY))
        .unwrap();
    assert!(
        p.tensions
            .iter()
            .all(|x| x.kind != TensionKind::PremiseShift),
        "{:#?}",
        p.tensions
    );
}

#[test]
fn r6112_text_link_pin_and_inflight_edits_still_shift() {
    let (_d, mut r, s) = stale();
    // a claim of canon that cites C and E with pins, then a landing that edits both: P keeps
    // stale pins as D does
    let w = put(
        &mut r,
        "p",
        json!([{"op": "create", "type": "claim", "id": "$p", "parent": s.section.to_string(),
                "body": format!("P builds on {{{{{}}}}} and {{{{{}}}}}.", s.c, s.e)}]),
    );
    let p = created(&w, "$p");
    land(&mut r, "p").unwrap();
    put(&mut r, "edit2", upd(&s.c, "one, changed again"));
    put(&mut r, "edit2", upd(&s.e, "two, changed again"));
    land(&mut r, "edit2").unwrap();
    assert!(of_kind(&r, TensionKind::PremiseShift).is_empty());
    let (_, canon_p) = both(&r, "p", &p);
    let body = canon_p.body.clone();
    let tracking = r.store().tracking().clone();

    // a text edit: content differs
    let text = change_of(&put(&mut r, "text", upd(&p, &format!("{body} More."))));
    let (mine, canon) = both(&r, "text", &p);
    assert_ne!(
        mine.content_hash_with(&tracking),
        canon.content_hash_with(&tracking)
    );
    assert_eq!(mine.pins, canon.pins, "the stale pins are kept");
    assert!(!shifts_of(&r, &text, &s.c).is_empty());

    // a link edit: the links enter the content hash
    let link = change_of(&put(
        &mut r,
        "link",
        json!([{"op": "update", "id": p.to_string(),
                "links": {"decided_by": [{"target": s.d.to_string()}]}}]),
    ));
    let (mine, canon) = both(&r, "link", &p);
    assert_ne!(mine.links, canon.links);
    assert_ne!(
        mine.content_hash_with(&tracking),
        canon.content_hash_with(&tracking)
    );
    assert!(!shifts_of(&r, &link, &s.c).is_empty());

    // a local pin edit: E repinned, C still stale
    let pin = change_of(&put(
        &mut r,
        "pin",
        json!([{"op": "repin", "id": p.to_string(), "targets": [s.e.to_string()]}]),
    ));
    let (mine, canon) = both(&r, "pin", &p);
    assert_eq!(
        mine.content_hash_with(&tracking),
        canon.content_hash_with(&tracking)
    );
    assert_ne!(mine.pins, canon.pins);
    assert!(!shifts_of(&r, &pin, &s.c).is_empty());
    assert!(shifts_of(&r, &pin, &s.e).is_empty(), "E is repinned");

    // the canon forms keep canon's side
    for c in [&text, &link, &pin] {
        assert!(
            shifts_of(&r, c, &s.c).iter().all(|t| has_canon(t)),
            "{:#?}",
            shifts_of(&r, c, &s.c)
        );
    }

    // an in-flight changer of C shifts a tracking-only write's premise: their pair is kept
    let t = track(&mut r, "t", &s.d, "M2d2");
    assert!(shifts_of(&r, &t, &s.c).is_empty(), "no canon form");
    let changer = change_of(&put(&mut r, "x", upd(&s.c, "one, as x has it")));
    let pair = shifts_of(&r, &t, &s.c);
    assert_eq!(pair.len(), 1, "{pair:#?}");
    assert!(pair[0].sides.contains(&SideRef::Change(changer)));
    assert!(!has_canon(&pair[0]), "{pair:#?}");

    // a foreign pin edit
    a_foreign_pin_edit_still_shifts();
}

#[test]
fn r6112_incremental_and_rebuilt_tracking_results_match() {
    let (_d, mut r, s) = stale();
    same_as_rebuilt(&r, "stale canon");
    let t = track(&mut r, "t", &s.d, "M2d2");
    same_as_rebuilt(&r, "tracking write");
    assert!(shifts_of(&r, &t, &s.c).is_empty());
    // a second tracking write of the view: it is the live write now
    let t = track(&mut r, "t", &s.d, "M2d3");
    same_as_rebuilt(&r, "second tracking write");
    assert!(shifts_of(&r, &t, &s.c).is_empty());
    put(&mut r, "x", upd(&s.c, "one, as x has it"));
    same_as_rebuilt(&r, "an in-flight changer");
    assert_eq!(shifts_of(&r, &t, &s.c).len(), 1);
    r.reindex().unwrap();
    same_as_rebuilt(&r, "after reindex");
}

// ---- the foreign pin: a citer whose only difference from canon is the pin of a cited block

const PROFILE: &str = "pf-AGNT1";

fn cited() -> RepoId {
    RepoId([7; 16])
}

/// A cited block, as the cited side delivers it.
fn block(id_: &str, body: &str) -> Block {
    Block {
        id: id(id_),
        block_type: "claim".into(),
        parent: None,
        order: "V".into(),
        fields: BTreeMap::<String, FieldValue>::new(),
        body: body.into(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

fn stream(dir: &Path, name: &str, repo: RepoId, selected: &[&Block]) -> File {
    let derived = ForeignDerived {
        status: None,
        lifecycle: None,
        superseded_by: vec![],
    };
    let versions: Vec<ForeignVersion> = selected
        .iter()
        .map(|b| ForeignVersion {
            id: b.id.clone(),
            version: b.version_hash(),
            content: b.content_hash(),
            encoding: 0,
            derived: derived.clone(),
        })
        .collect();
    let delivery = DeliveryRecord {
        publication: ForeignPublication {
            tag: name.into(),
            profile: PROFILE.into(),
            profile_version: None,
        },
        selection: selection_identity(versions.iter().map(|v| (&v.id, &v.version))).unwrap(),
        versions,
        shells: vec![],
    };
    let header = StreamHeader::link_delivery(baseline_features(), repo, Hash::of(name.as_bytes()));
    let mut w = StreamWriter::new_delivery(Vec::new(), &header, &delivery).unwrap();
    for b in selected {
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
    std::fs::write(&path, w.finish().unwrap().0).unwrap();
    File::open(path).unwrap()
}

fn deliver(r: &mut Rdy, dir: &Path, name: &str, link: &BlockId, selected: &[&Block]) {
    let source = ForeignSource::Link {
        link: link.to_string(),
        site: "hub.example".into(),
        at_ms: 1_760_000_000_000,
    };
    take_delivery(r, &stream(dir, name, cited(), selected), &source, None)
        .unwrap_or_else(|e| panic!("take {name}: {e:?}"));
}

/// The foreign-pin case of `r6112_text_link_pin_and_inflight_edits_still_shift`, over a project
/// with a repo link.
fn a_foreign_pin_edit_still_shifts() {
    let (_d, mut r) = project();
    let files = tempfile::tempdir().unwrap();
    let w = put(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d",
             "fields": {"title": "Guide", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d",
             "fields": {"title": "Rules"}},
            {"op": "create", "type": "repo_link", "id": "$l", "parent": "$d",
             "fields": {"alias": "core", "repo": cited().to_string(), "profile": PROFILE}},
            {"op": "create", "type": "claim", "id": "$a", "parent": "$s", "body": "A holds."}
        ]),
    );
    land(&mut r, "seed").unwrap();
    let (s, link, a) = (created(&w, "$s"), created(&w, "$l"), created(&w, "$a"));
    deliver(
        &mut r,
        files.path(),
        "v1",
        &link,
        &[&block("c-FRGNP", "Retries back off.")],
    );
    let body = format!("P builds on {{{{{a}}}}} and {{{{core:c-FRGNP}}}}.");
    let w = put(
        &mut r,
        "p",
        json!([{"op": "create", "type": "claim", "id": "$p", "parent": s.to_string(), "body": body}]),
    );
    let p = created(&w, "$p");
    land(&mut r, "p").unwrap();
    put(&mut r, "edit", upd(&a, "A changed."));
    land(&mut r, "edit").unwrap();
    deliver(
        &mut r,
        files.path(),
        "v2",
        &link,
        &[&block("c-FRGNP", "Retries stop after three tries.")],
    );
    assert!(of_kind(&r, TensionKind::PremiseShift).is_empty());
    // the citation of the cited block is dropped and written again: it pins what v2 delivers
    let (_, canon) = both(&r, "seed", &p);
    put(&mut r, "f", upd(&p, &format!("P builds on {{{{{a}}}}}.")));
    let f = change_of(&put(&mut r, "f", upd(&p, &canon.body)));
    let tracking = r.store().tracking().clone();
    let (mine, canon) = both(&r, "f", &p);
    assert_eq!(
        mine.content_hash_with(&tracking),
        canon.content_hash_with(&tracking)
    );
    assert_eq!(mine.links, canon.links);
    assert_eq!(mine.pins, canon.pins, "A's stale pin is kept");
    assert_ne!(mine.foreign.pins, canon.foreign.pins);
    let shifts = shifts_of(&r, &f, &a);
    assert_eq!(
        shifts.len(),
        1,
        "{:#?}",
        of_kind(&r, TensionKind::PremiseShift)
    );
    assert!(has_canon(&shifts[0]), "{shifts:#?}");
}
