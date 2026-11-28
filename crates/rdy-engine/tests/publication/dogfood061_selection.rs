//! r616 (D-JXBMC, D-69YCN, D-P3YD5): a hiding profile also hides each section that held children
//! before the filter and shows no content after it, whatever the section's own status. A section
//! with its own text, a surviving content block, a surviving removal notice or a surviving
//! section with content stays. A supporting block is no content; a title alone is none.
use rdy_engine::publication::{self, ReadPublicationSource, Resolved};
use rdy_engine::*;
use rdy_model::redaction::RedactedBlockIdentity;
use rdy_model::*;
use std::collections::{BTreeMap, BTreeSet};

fn bid(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

fn blk(id: &str, ty: &str, parent: Option<&str>, order: &str) -> Block {
    Block {
        id: bid(id),
        block_type: ty.into(),
        parent: parent.map(bid),
        order: order.into(),
        fields: BTreeMap::new(),
        body: String::new(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

fn with(mut b: Block, k: &str, v: FieldValue) -> Block {
    b.fields.insert(k.into(), v);
    b
}

fn text(mut b: Block, body: &str) -> Block {
    b.body = body.into();
    b
}

fn planned(b: Block) -> Block {
    with(b, "planned", FieldValue::Bool(true))
}

fn s(v: &str) -> FieldValue {
    FieldValue::Str(v.into())
}

fn doc(id: &str, name: &str, order: &str) -> Block {
    with(
        with(
            with(blk(id, "doc", None, order), "name", s(name)),
            "title",
            s(name),
        ),
        "doc_type",
        s("page"),
    )
}

fn section(id: &str, parent: &str, order: &str) -> Block {
    with(blk(id, "section", Some(parent), order), "title", s(id))
}

fn prose(id: &str, parent: &str, order: &str) -> Block {
    text(blk(id, "prose", Some(parent), order), "Some words.")
}

fn decision(id: &str, parent: &str, order: &str) -> Block {
    with(
        with(
            blk(id, "decision", Some(parent), order),
            "status",
            s("accepted"),
        ),
        "statement",
        s("A ruling."),
    )
}

fn profile(id: &str, key: &str, select: &[&str], mark: bool) -> Block {
    let mut b = blk(id, "publication_profile", Some("d-ADM1N"), "z");
    b.fields.insert("key".into(), s(key));
    b.fields.insert("title".into(), s("Profile title"));
    b.fields.insert("audience".into(), s("public"));
    if mark {
        b.fields.insert("planned".into(), s("mark"));
    }
    b.fields.insert(
        "select".into(),
        FieldValue::List(select.iter().map(|x| s(x)).collect()),
    );
    b
}

fn synth(blocks: Vec<Block>) -> Materialized {
    Materialized::build(
        StateSnapshot {
            blocks: BTreeMap::new(),
        },
        blocks.into_iter().map(|b| (b.id.clone(), b)).collect(),
    )
}

fn resolve(m: &Materialized, key: &str) -> Resolved {
    let dir = tempfile::tempdir().unwrap();
    let r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let st = r.read();
    let pack = rdy_schema::PackSet::with_builtin()
        .resolve("rdy-standard")
        .unwrap();
    let source = ReadPublicationSource::with_settings(&st, &pack, "Project", None);
    publication::resolve_source(&source, m, key).unwrap()
}

fn ids(res: &Resolved) -> BTreeSet<String> {
    res.entries.iter().map(|e| e.id.to_string()).collect()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn stub(id: &str, ty: &str, parent: &str) -> Block {
    Block::redacted(
        bid(id),
        ty.into(),
        Some(bid(parent)),
        "m".into(),
        RedactedBlockIdentity {
            version: Hash::of(format!("version of {id}").as_bytes()),
            content_hash: Hash::of(format!("content of {id}").as_bytes()),
            frozen: false,
            request: Hash::of(b"a removal request"),
        },
    )
}

/// One doc with every section shape the rule separates, and a marking profile beside the hiding
/// one.
fn fixture() -> Materialized {
    synth(vec![
        doc("d-ADM1N", "admin", "a"),
        profile("pf-PBC01", "hide", &["d-PAGE1", "d-PN001"], false),
        profile("pf-PBC02", "mark", &["d-PAGE1", "d-PN001"], true),
        doc("d-PAGE1", "page", "b"),
        // nested headings: the inner one empties, then the outer one
        section("s-QA001", "d-PAGE1", "a"),
        section("s-QA002", "s-QA001", "a"),
        planned(prose("p-GA001", "s-QA002", "a")),
        // an unplanned shell holding a planned section that keeps a shown note
        section("s-HD001", "d-PAGE1", "b"),
        planned(section("s-SH001", "s-HD001", "a")),
        with(
            text(
                blk("n-SW001", "note", Some("s-SH001"), "a"),
                "Shipped note.",
            ),
            "since",
            s("1.0.0"),
        ),
        // a section that was empty before the filter
        section("s-EM001", "d-PAGE1", "c"),
        // one surviving child beside a hidden one
        section("s-NE001", "d-PAGE1", "d"),
        planned(prose("p-GA002", "s-NE001", "a")),
        prose("p-SW002", "s-NE001", "b"),
        // supporting blocks alone are no content
        section("s-SP001", "d-PAGE1", "e"),
        decision("D-0AA01", "s-SP001", "a"),
        // its own words keep a section; a blank body does not
        text(section("s-TX001", "d-PAGE1", "f"), "Words of the section."),
        planned(prose("p-GA003", "s-TX001", "a")),
        text(section("s-BK001", "d-PAGE1", "g"), "  \n\t"),
        planned(prose("p-GA004", "s-BK001", "a")),
        // a surviving removal notice keeps a section
        section("s-RD001", "d-PAGE1", "h"),
        stub("p-RD001", "prose", "s-RD001"),
        planned(prose("p-GA005", "s-RD001", "a")),
        // a planned section that holds a supporting block only is hidden (O13)
        planned(section("s-PD001", "d-PAGE1", "i")),
        decision("D-0AA03", "s-PD001", "a"),
        // a planned doc that holds a decision only keeps its doc rule
        planned(doc("d-PN001", "plan", "c")),
        decision("D-0AA02", "d-PN001", "a"),
    ])
}

#[test]
fn r616_hide_prunes_only_sections_emptied_by_filter() {
    let m = fixture();
    let res = resolve(&m, "hide");
    assert_eq!(
        ids(&res),
        set(&[
            "d-PAGE1", "d-PN001", "D-0AA02", "p-RD001", "n-SW001", "p-SW002", "s-EM001", "s-HD001",
            "s-NE001", "s-RD001", "s-SH001", "s-TX001"
        ])
    );
    // a planned section that holds a shown block is a shell; a planned doc keeps its shell
    // beside a decision alone
    assert_eq!(res.shells, BTreeSet::from([bid("s-SH001"), bid("d-PN001")]));
    // every newly hidden section is hidden, with what it held, and never a shell
    let hidden: BTreeSet<String> = res.hidden_planned.ids().map(ToString::to_string).collect();
    for id in [
        "s-QA001", "s-QA002", "s-SP001", "D-0AA01", "s-BK001", "p-GA001", "p-GA004", "s-PD001",
        "D-0AA03",
    ] {
        assert!(hidden.contains(id), "{id} is hidden");
        assert!(!res.shells.contains(&bid(id)), "{id} is no shell");
    }
    // the surviving tree keeps every parent
    for e in &res.entries {
        let kept = res.m.get(&e.id).unwrap();
        if let Some(p) = &kept.parent {
            assert!(res.m.get(p).is_some(), "{}'s parent {p} is kept", e.id);
        }
    }
    // an output of the same selection twice is the same selection
    assert_eq!(res.selection_hash, resolve(&m, "hide").selection_hash);

    // a marking profile hides nothing
    let marked = resolve(&m, "mark");
    assert!(marked.shells.is_empty());
    assert_eq!(marked.hidden_planned.ids().count(), 0);
    for id in ["s-QA001", "s-QA002", "s-SP001", "s-BK001", "p-GA001"] {
        assert!(ids(&marked).contains(id), "{id} stays under mark");
    }
}
