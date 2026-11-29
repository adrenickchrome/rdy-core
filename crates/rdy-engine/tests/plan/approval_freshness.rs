//! r6207 (D-SDSV2, D-ME2HD, D-P4ZQ7; D-XF2HP, D-Y49PX, D-CC90E, D-6B1W1): an approval binds the
//! version's reached content and the assessment it was shown on.
//!
//! - A landing since the assessment's base that adds, removes or changes a `supersedes`,
//!   `revokes` or `refines` relation whose target is in the version's reach moves the version,
//!   though it writes no block of the reach. A relation to a block outside the reach does not.
//! - A removal moves the version only when it erases content the assessment holds: every
//!   version of a reached id, the assessed version of a reached block, a blob such a version
//!   references, or the held version of a cited block of the foreign reach. Another version,
//!   blob, source or block leaves the card usable.
use crate::common;

use rdy_engine::answer::AnswerRequest;
use rdy_engine::answer::relay::RelayInput;
use rdy_engine::foreign_delivery::take_delivery;
use rdy_engine::pending::{CARD_MAX_TOKENS, Item, PendingQuery};
use rdy_engine::redaction::RedactInput;
use rdy_engine::*;
use rdy_model::foreign::{ForeignDerived, ForeignPublication, ForeignSource, ForeignVersion};
use rdy_model::*;
use rdy_store::codec;
use rdy_store::format::baseline_features;
use rdy_store::kinds;
use rdy_store::object_refs::ObjectKey;
use rdy_store::sync_stream::{DeliveryRecord, StreamHeader, StreamRecord, StreamWriter};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;

const PERSON: &str = "human:qa";

fn writer() -> Session {
    Session::human(PERSON.into(), Role::Writer).unwrap()
}

fn approver() -> Session {
    Session::human(PERSON.into(), Role::Approver).unwrap()
}

fn id(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

/// One update op: `target`'s body becomes `body`.
fn upd(target: &BlockId, body: &str) -> Value {
    json!([{"op": "update", "id": target.to_string(), "body": body}])
}

fn typo() -> Option<Justification> {
    Some(Justification::Editorial {
        class: EditorialClass::Typo,
        reason: "typo".into(),
    })
}

fn put(r: &mut Rdy, view: &str, ops: Value, justification: Option<Justification>) -> WriteResult {
    r.write(
        &writer(),
        WriteRequest {
            view: view.into(),
            ops: parse_ops(ops.as_array().unwrap().clone()).unwrap(),
            justification,
            message: format!("write to {view}"),
        },
    )
    .unwrap_or_else(|e| panic!("write to {view}: {e}"))
}

fn propose(r: &mut Rdy, view: &str) -> ProposalInfo {
    let p = r
        .propose(&writer(), view, view, Some(common::TEST_SUMMARY))
        .unwrap_or_else(|e| panic!("propose {view}: {e} {:#?}", e.issues));
    assert!(p.ready, "{view}: {:#?}", p.issues);
    p
}

/// Proposes and lands `view`, its exceptions confirmed; returns the landing.
fn land(r: &mut Rdy, view: &str) -> Hash {
    let p = propose(r, view);
    common::confirm_exceptions(r, &approver(), &p);
    r.land(&approver(), &p.id)
        .unwrap_or_else(|e| panic!("land {view}: {e}"))
        .parse()
        .unwrap()
}

fn queue(r: &Rdy) -> Vec<Item> {
    r.read()
        .pending(&PendingQuery {
            person: PERSON.into(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .expect("pending")
        .items
}

fn item_of(r: &Rdy, r#ref: &str) -> Item {
    queue(r)
        .into_iter()
        .find(|i| i.r#ref == r#ref)
        .unwrap_or_else(|| panic!("no item {ref}"))
}

/// The person's own approval of `r#ref`, bound to `card_hash`.
fn approve(
    r: &mut Rdy,
    r#ref: &str,
    card_hash: &str,
) -> Result<rdy_engine::answer::AnswerInfo, RdyError> {
    r.answer(
        &approver(),
        PERSON,
        AnswerRequest {
            r#ref: r#ref.into(),
            option: "approve".into(),
            card_hash: Some(card_hash.into()),
            note: None,
            relay: RelayInput::default(),
            brief: None,
        },
    )
}

/// The refusal message of a version `p` that landing `l` moved by changing `ids`.
fn moved(p: &ProposalInfo, l: Hash, ids: &str) -> String {
    format!(
        "proposal {} moved: landing {} changed {ids} after its assessment",
        p.r#ref,
        l.short()
    )
}

// ---- decision relations ----

/// Canon: doc `spec`, section `Rules`, claim x, decision d that depends on x, and decision e,
/// which depends on nothing the version reaches. View `w` edits x (a typo), so d is in its
/// reach and e is not.
struct Rel {
    _dir: tempfile::TempDir,
    r: Rdy,
    s: BlockId,
    d: BlockId,
    e: BlockId,
    p: ProposalInfo,
}

fn decide(r: &mut Rdy, view: &str, d: DecisionInput) -> BlockId {
    let w = r
        .decide(&writer(), view, d)
        .unwrap_or_else(|e| panic!("decide in {view}: {e}"));
    id(&w.created["$decision"])
}

fn relations() -> Rel {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&dir.path().join("p"), "rdy-standard").unwrap();
    let w = put(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$x", "parent": "$s", "body": "X holds."},
            {"op": "create", "type": "claim", "id": "$z", "parent": "$s", "body": "Z stands alone."}
        ]),
        None,
    );
    land(&mut r, "seed");
    let s = id(&w.created["$s"]);
    let x = id(&w.created["$x"]);
    let z = id(&w.created["$z"]);
    let d = decide(
        &mut r,
        "ds",
        DecisionInput {
            parent: s.to_string(),
            statement: "X stays short".into(),
            depends_on: vec![x.to_string()],
            ..Default::default()
        },
    );
    let e = decide(
        &mut r,
        "ds",
        DecisionInput {
            parent: s.to_string(),
            statement: "Z stays alone".into(),
            depends_on: vec![z.to_string()],
            ..Default::default()
        },
    );
    land(&mut r, "ds");
    put(&mut r, "w", upd(&x, "X holds, as written."), typo());
    let p = propose(&mut r, "w");
    let a: Hash = p.assessment.as_deref().unwrap().parse().unwrap();
    let reach = r.read().reader().assessment(&a).unwrap().reach;
    assert!(reach.contains(&d), "{reach:?}");
    assert!(!reach.contains(&e), "{reach:?}");
    Rel {
        _dir: dir,
        r,
        s,
        d,
        e,
        p,
    }
}

/// A new decision under `s` with `statement` that links `link` to `target`, written in `view`.
fn relate(r: &mut Rdy, view: &str, s: &BlockId, link: &str, target: &BlockId) {
    let statement = format!("{link} {target}");
    match link {
        "supersedes" => {
            r.supersede(
                &writer(),
                view,
                target.as_str(),
                None,
                DecisionInput {
                    parent: s.to_string(),
                    statement,
                    ..Default::default()
                },
            )
            .unwrap_or_else(|e| panic!("supersede {target}: {e}"));
        }
        "revokes" => {
            r.revoke(
                &writer(),
                view,
                target.as_str(),
                "no longer needed",
                s.as_str(),
                None,
            )
            .unwrap_or_else(|e| panic!("revoke {target}: {e}"));
        }
        "refines" => {
            decide(
                r,
                view,
                DecisionInput {
                    parent: s.to_string(),
                    statement,
                    refines: vec![target.to_string()],
                    ..Default::default()
                },
            );
        }
        other => panic!("no relation {other}"),
    }
}

/// D-ME2HD, D-SDSV2: a supersede, a revoke and a refine of a decision in the version's reach,
/// each landed outside the reach (it writes only its new decision), move the version: the
/// approval is refused with the reached decision named and lands nothing. The same relation to
/// a decision outside the reach leaves the version: it lands.
#[test]
fn r6207_decision_reversal_moves_reached_version() {
    for link in ["supersedes", "revokes", "refines"] {
        let Rel {
            _dir,
            mut r,
            s,
            d,
            p,
            ..
        } = relations();
        relate(&mut r, "rev", &s, link, &d);
        let l = land(&mut r, "rev");
        let head = r.read().canon_head();
        let e = r.land(&approver(), &p.id).unwrap_err();
        assert_eq!(e.code, E_PROPOSAL_MOVED, "{link}: {e:#?}");
        assert_eq!(e.message, moved(&p, l, d.as_str()), "{link}");
        assert_eq!(r.read().canon_head(), head, "{link}: nothing landed");
    }
    for link in ["supersedes", "revokes", "refines"] {
        let Rel {
            _dir,
            mut r,
            s,
            e,
            p,
            ..
        } = relations();
        relate(&mut r, "rev", &s, link, &e);
        land(&mut r, "rev");
        common::confirm_exceptions(&mut r, &approver(), &p);
        r.land(&approver(), &p.id)
            .unwrap_or_else(|err| panic!("{link} of {e}: {err:#?}"));
    }
}

// ---- removals ----

fn redact(r: &mut Rdy, view: &str, target: String) -> ProposalInfo {
    let res = r
        .redact_in(
            &writer(),
            view,
            RedactInput {
                targets: vec![target.clone()],
                reason_class: "personal".into(),
                reason: "a name".into(),
                dry_run: false,
            },
        )
        .unwrap_or_else(|e| panic!("redact {target}: {e}"));
    assert!(res.redaction.is_some(), "{target}: the request is recorded");
    r.propose(&writer(), view, "Remove a name", Some("Removes a name."))
        .unwrap_or_else(|e| panic!("propose the removal of {target}: {e}"))
}

/// Lands the removal of `target` in its own view; returns the landing.
fn remove(r: &mut Rdy, view: &str, target: String) -> Hash {
    let p = redact(r, view, target);
    r.land(&approver(), &p.id)
        .unwrap_or_else(|e| panic!("land the removal in {view}: {e}"))
        .parse()
        .unwrap()
}

/// Canon: doc `notes`, section `Ideas`, claim a, prose b that cites a ("{{a}}") at two
/// versions, and two figures: f of blob `fb`, g of blob `gb`. View `w` edits a and f's alt text,
/// so a, b (which cites a) and f are in its reach, at b's second version; g is not.
struct Rm {
    _dir: tempfile::TempDir,
    r: Rdy,
    b: BlockId,
    b1: Hash,
    b2: Hash,
    f: BlockId,
    fb: Hash,
    gb: Hash,
    p: ProposalInfo,
}

fn removals() -> Rm {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&dir.path().join("p"), "rdy-standard").unwrap();
    let fb = r.store_mut().put_blob(b"figure f bytes").unwrap();
    let gb = r.store_mut().put_blob(b"figure g bytes").unwrap();
    r.invalidate();
    let w = put(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$n", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$t", "parent": "$n", "fields": {"title": "Ideas"}},
            {"op": "create", "type": "claim", "id": "$a", "parent": "$t", "body": "A holds."},
            {"op": "create", "type": "prose", "id": "$b", "parent": "$t", "body": "Ann wrote {{$a}}."},
            {"op": "create", "type": "figure", "id": "$f", "parent": "$t", "fields": {"blob": fb.to_string(), "media_type": "application/octet-stream", "alt": "f"}},
            {"op": "create", "type": "figure", "id": "$g", "parent": "$t", "fields": {"blob": gb.to_string(), "media_type": "application/octet-stream", "alt": "g"}}
        ]),
        None,
    );
    land(&mut r, "seed");
    let g = |k: &str| id(&w.created[k]);
    let (a, b, f) = (g("$a"), g("$b"), g("$f"));
    let version = |r: &Rdy, b: &BlockId| {
        r.read()
            .materialized(&Scope::Canon)
            .unwrap()
            .version_of(b)
            .unwrap()
    };
    let b1 = version(&r, &b);
    put(
        &mut r,
        "b2",
        upd(&b, &format!("Ann Lee wrote {{{{{a}}}}}.")),
        typo(),
    );
    land(&mut r, "b2");
    let b2 = version(&r, &b);
    put(
        &mut r,
        "w",
        json!([
            {"op": "update", "id": a.to_string(), "body": "A holds twice."},
            {"op": "update", "id": f.to_string(), "fields": {"alt": "the f figure"}}
        ]),
        typo(),
    );
    let p = propose(&mut r, "w");
    let assessment: Hash = p.assessment.as_deref().unwrap().parse().unwrap();
    let reach = r.read().reader().assessment(&assessment).unwrap().reach;
    assert!(reach.contains(&b) && reach.contains(&f), "{reach:?}");
    assert!(!reach.contains(&g("$g")), "{reach:?}");
    Rm {
        _dir: dir,
        r,
        b,
        b1,
        b2,
        f,
        fb,
        gb,
        p,
    }
}

/// 96285aed, D-CC90E, D-ME2HD: a landed removal of a reached block refuses the approval of the
/// card shown before it once, with the corrected card; that card has a new hash, and an
/// approval bound to it lands.
#[test]
fn r6207_removal_moves_card_then_corrected_card_lands() {
    let Rm {
        _dir, mut r, b, p, ..
    } = removals();
    let shown = item_of(&r, &p.r#ref);
    let l = remove(&mut r, "rm", b.to_string());
    let head = r.read().canon_head();
    let e = approve(&mut r, &p.r#ref, &shown.card_hash).unwrap_err();
    assert_eq!(e.code, E_PROPOSAL_MOVED, "{e:#?}");
    assert_eq!(e.message, moved(&p, l, b.as_str()));
    assert_eq!(
        e.fix,
        format!(
            "review the fresh card in corrected and approve {} again",
            p.r#ref
        )
    );
    assert_eq!(r.read().canon_head(), head, "nothing landed");
    let fresh = item_of(&r, &p.r#ref);
    assert_eq!(
        e.corrected,
        Some(
            json!({"card": {"ref": fresh.r#ref, "card_hash": fresh.card_hash, "card": fresh.card}})
        )
    );
    assert_ne!(
        fresh.card_hash, shown.card_hash,
        "the corrected card binds again"
    );
    let info = approve(&mut r, &p.r#ref, &fresh.card_hash).expect("the corrected card lands");
    assert!(info.landing.is_some());
}

/// D-6B1W1, D-ME2HD: an exact removal moves the version only through content it
/// holds. A blob a reached block references and every version of a reached block move it; a
/// blob no reached block references does not. The held version of a cited block of the
/// foreign reach moves it; another delivered block of the same source does not.
#[test]
fn r6207_blob_and_foreign_removals_match_held_content() {
    // an unrelated blob: the version lands on the card shown
    let Rm {
        _dir, mut r, gb, p, ..
    } = removals();
    let shown = item_of(&r, &p.r#ref);
    remove(&mut r, "rm", format!("blob:{gb}"));
    approve(&mut r, &p.r#ref, &shown.card_hash).expect("an unrelated blob leaves the card");
    // the blob of reached figure f
    let Rm {
        _dir,
        mut r,
        f,
        fb,
        p,
        ..
    } = removals();
    let shown = item_of(&r, &p.r#ref);
    let l = remove(&mut r, "rm", format!("blob:{fb}"));
    let e = approve(&mut r, &p.r#ref, &shown.card_hash).unwrap_err();
    assert_eq!(e.code, E_PROPOSAL_MOVED, "{e:#?}");
    assert_eq!(e.message, moved(&p, l, f.as_str()));

    // a cited block: the held version of a block the version cites moves it
    let mut fx = cited_world();
    let shown = item_of(&fx.r, &fx.p.r#ref);
    remove(
        &mut fx.r,
        "rm",
        format!("core:{}@{}", fx.other.id, fx.other.version_hash()),
    );
    approve(&mut fx.r, &fx.p.r#ref, &shown.card_hash).expect("an unrelated cited block");
    let mut fx = cited_world();
    let shown = item_of(&fx.r, &fx.p.r#ref);
    let l = remove(
        &mut fx.r,
        "rm",
        format!("core:{}@{}", fx.cited.id, fx.cited.version_hash()),
    );
    let e = approve(&mut fx.r, &fx.p.r#ref, &shown.card_hash).unwrap_err();
    assert_eq!(e.code, E_PROPOSAL_MOVED, "{e:#?}");
    assert_eq!(e.message, moved(&fx.p, l, &format!("core:{}", fx.cited.id)));
}

/// A removal of an older version of a reached block, which the assessment
/// does not hold, leaves the card usable; a removal of the assessed version moves it.
#[test]
fn r6207_old_version_removal_does_not_move_current_reach() {
    let Rm {
        _dir,
        mut r,
        b,
        b1,
        p,
        ..
    } = removals();
    let shown = item_of(&r, &p.r#ref);
    remove(&mut r, "rm", format!("{b}@{b1}"));
    approve(&mut r, &p.r#ref, &shown.card_hash).expect("an older version leaves the card");
    let Rm {
        _dir,
        mut r,
        b,
        b2,
        p,
        ..
    } = removals();
    let shown = item_of(&r, &p.r#ref);
    let l = remove(&mut r, "rm", format!("{b}@{b2}"));
    let e = approve(&mut r, &p.r#ref, &shown.card_hash).unwrap_err();
    assert_eq!(e.code, E_PROPOSAL_MOVED, "{e:#?}");
    assert_eq!(e.message, moved(&p, l, b.as_str()));
}

// ---- repo links: one cited repo, one delivery ----

const PROFILE: &str = "pf-AGNT1";

fn cited() -> RepoId {
    RepoId([7; 16])
}

fn cited_claim(id_: &str, body: &str) -> Block {
    Block {
        id: id(id_),
        block_type: "claim".into(),
        parent: None,
        order: "V".into(),
        fields: BTreeMap::new(),
        body: body.into(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

/// A link delivery stream of `selected`, written to `dir/name` and opened.
fn stream(dir: &Path, name: &str, selected: &[&Block]) -> File {
    let mut selected = selected.to_vec();
    selected.sort_by(|a, b| a.id.cmp(&b.id));
    let versions: Vec<ForeignVersion> = selected
        .iter()
        .map(|b| ForeignVersion {
            id: b.id.clone(),
            version: b.version_hash(),
            content: b.content_hash(),
            encoding: 0,
            derived: ForeignDerived::default(),
        })
        .collect();
    let delivery = DeliveryRecord {
        publication: ForeignPublication {
            tag: name.into(),
            profile: PROFILE.into(),
            profile_version: None,
        },
        selection: rdy_model::foreign::selection_identity(
            versions.iter().map(|v| (&v.id, &v.version)),
        )
        .unwrap(),
        versions,
        shells: vec![],
    };
    let header =
        StreamHeader::link_delivery(baseline_features(), cited(), Hash::of(name.as_bytes()));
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
    std::fs::write(&path, w.finish().unwrap().0).unwrap();
    File::open(path).unwrap()
}

/// A project linked to the cited repo as `core`, which delivered claims `cited` and `other`;
/// view `w` writes a claim that builds on `cited` alone.
struct Cited {
    _dir: tempfile::TempDir,
    r: Rdy,
    cited: Block,
    other: Block,
    p: ProposalInfo,
}

fn cited_world() -> Cited {
    let dir = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&dir.path().join("p"), "rdy-standard").unwrap();
    let seeded = put(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"title": "Guide", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "repo_link", "id": "$a", "parent": "$d",
             "fields": {"alias": "core", "repo": cited().to_string(), "profile": PROFILE}}
        ]),
        None,
    );
    land(&mut r, "seed");
    let held = cited_claim("c-FRGNA", "Retries back off.");
    let other = cited_claim("c-FRGNB", "Ann owns the queue.");
    let src = ForeignSource::Link {
        link: seeded.created["$a"].clone(),
        site: "hub.example".into(),
        at_ms: 1_760_000_000_000,
    };
    take_delivery(
        &mut r,
        &stream(files.path(), "v1", &[&held, &other]),
        &src,
        None,
    )
    .unwrap();
    put(
        &mut r,
        "w",
        json!([{"op": "create", "type": "claim", "id": "$b", "parent": seeded.created["$s"],
                "body": "Builds on {{core:c-FRGNA}}."}]),
        None,
    );
    let p = propose(&mut r, "w");
    Cited {
        _dir: dir,
        r,
        cited: held,
        other,
        p,
    }
}

// ---- the binding ----

/// D-SDSV2, D-P4ZQ7: a landing in the version's reach changes what the
/// assessment holds but not the card's prose. The corrected card reads the same and has a new
/// hash; a replay of the old hash is refused and lands nothing; the new hash lands.
#[test]
fn r6207_same_text_corrected_card_has_new_hash() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&dir.path().join("p"), "rdy-standard").unwrap();
    let w = put(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$n", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$t", "parent": "$n", "fields": {"title": "Ideas"}},
            {"op": "create", "type": "claim", "id": "$x", "parent": "$t", "body": "X holds."},
            {"op": "create", "type": "claim", "id": "$y", "parent": "$t", "body": "Y builds on {{$x}}."}
        ]),
        None,
    );
    land(&mut r, "seed");
    let (x, y) = (id(&w.created["$x"]), id(&w.created["$y"]));
    put(&mut r, "a", upd(&x, "X holds twice."), typo());
    let p = propose(&mut r, "a");
    let shown = item_of(&r, &p.r#ref);
    put(
        &mut r,
        "l",
        upd(&y, &format!("Y builds on {{{{{x}}}}} twice.")),
        typo(),
    );
    let l = land(&mut r, "l");
    let head = r.read().canon_head();
    let e = approve(&mut r, &p.r#ref, &shown.card_hash).unwrap_err();
    assert_eq!(e.code, E_PROPOSAL_MOVED, "{e:#?}");
    assert_eq!(e.message, moved(&p, l, y.as_str()));
    let fresh = item_of(&r, &p.r#ref);
    assert_eq!(fresh.card, shown.card, "the prose is the same");
    assert_ne!(fresh.card_hash, shown.card_hash, "the binding is not");
    // the old hash, replayed, is refused and lands nothing
    let e = approve(&mut r, &p.r#ref, &shown.card_hash).unwrap_err();
    assert_eq!(e.code, E_PROPOSAL_MOVED, "{e:#?}");
    assert_eq!(r.read().canon_head(), head, "nothing landed");
    let info = approve(&mut r, &p.r#ref, &fresh.card_hash).expect("the corrected card lands");
    assert!(info.landing.is_some());
}

/// D-SDSV2, D-P4ZQ7: the presented approve card binds the stored assessment the queue selects,
/// outside its text: its hash is the wrapper of the stored card hash and that record's object
/// hash. An unrelated landing moves `base_status` and nothing else: the selection, the binding
/// and the hash stay, and the approval bound to the card shown first lands.
#[test]
fn r6207_unrelated_canon_keeps_selected_assessment() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&dir.path().join("p"), "rdy-standard").unwrap();
    let w = put(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$n", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$t", "parent": "$n", "fields": {"title": "Ideas"}},
            {"op": "create", "type": "claim", "id": "$z", "parent": "$t", "body": "Z stands alone."}
        ]),
        None,
    );
    land(&mut r, "seed");
    let z = id(&w.created["$z"]);
    put(&mut r, "a", upd(&z, "Z stands alone, now."), typo());
    let p = propose(&mut r, "a");
    let version: Hash = p.id.parse().unwrap();
    let selected = |r: &Rdy| {
        let st = r.read();
        st.reader()
            .assessment_of_proposal(&version, st.seq())
            .unwrap()
            .expect("a stored assessment")
    };
    let h0 = selected(&r);
    assert_eq!(p.assessment, Some(h0.to_string()));
    let shown = item_of(&r, &p.r#ref);
    assert_eq!(shown.assessment_binding, Some(h0));
    let stored = r.read().reader().assessment(&h0).unwrap().card.hash;
    let inner = Item {
        assessment_binding: None,
        ..shown.clone()
    };
    assert_eq!(rdy_engine::pending::card_hash(&inner), stored);
    let mut bytes = b"rdy-approve-assessment-1\0".to_vec();
    bytes.extend_from_slice(&stored.0);
    bytes.extend_from_slice(&h0.0);
    assert_eq!(shown.card_hash, Hash::of(&bytes).to_string());
    assert_eq!(
        serde_json::to_value(&shown).unwrap()["base_status"],
        "current"
    );
    // an unrelated landing: a new doc
    put(
        &mut r,
        "other",
        json!([{"op": "create", "type": "doc", "fields": {"name": "other", "title": "Other", "doc_type": "overview"}}]),
        None,
    );
    land(&mut r, "other");
    let after = item_of(&r, &p.r#ref);
    assert_eq!(
        serde_json::to_value(&after).unwrap()["base_status"],
        "moved"
    );
    assert_eq!(selected(&r), h0, "no assessment was written");
    assert_eq!(after.assessment_binding, Some(h0));
    assert_eq!(
        (&after.card, &after.card_hash),
        (&shown.card, &shown.card_hash)
    );
    let info = approve(&mut r, &p.r#ref, &shown.card_hash).expect("the card shown first lands");
    let landing: Hash = info.landing.unwrap().landing.parse().unwrap();
    assert_eq!(
        r.read().reader().landing(&landing).unwrap().assessment,
        Some(h0)
    );
}

// ---- the pin refresh's briefing ----

/// A briefed write of `ops` to `view` with `justification`.
fn put_briefed(
    r: &mut Rdy,
    view: &str,
    ops: Value,
    justification: Option<Justification>,
    brief: &brief::Briefing,
) -> WriteResult {
    r.write_briefed(
        &writer(),
        WriteRequest {
            view: view.into(),
            ops: parse_ops(ops.as_array().unwrap().clone()).unwrap(),
            justification,
            message: format!("write to {view}"),
        },
        Some(brief.base.token.clone()),
    )
    .unwrap_or_else(|e| panic!("briefed write to {view}: {e}"))
}

/// A registered briefing of `ids` in `scope`.
fn briefed(r: &Rdy, scope: &Scope, ids: &[&BlockId]) -> brief::Briefing {
    let b = r
        .read()
        .brief(
            scope,
            &brief::Coverage {
                ids: ids.iter().map(|s| s.to_string()).collect(),
                path: None,
            },
            None,
        )
        .unwrap_or_else(|e| panic!("brief {ids:?}: {e}"));
    b.register(&r.briefs());
    b
}

fn clarify() -> Option<Justification> {
    Some(Justification::Editorial {
        class: EditorialClass::Clarify,
        reason: "say it plainly".into(),
    })
}

/// 96285aed, D-XF2HP, D-ME2HD: a decision the version writes on stable content pins a claim the
/// version then changes. Propose adds the pin refresh, which updates the decision in stable
/// content: it registers its own briefing first and records it, so the version's readiness
/// finds it and the version is ready, with no briefing issue.
#[test]
fn r6207_pin_refresh_registers_brief_before_readiness() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&dir.path().join("p"), "rdy-standard").unwrap();
    let w = r
        .write_briefed(
            &writer(),
            WriteRequest {
                view: "seed".into(),
                ops: parse_ops(
                    json!([
                        {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview", "lifecycle": "stable"}},
                        {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Refunds"}},
                        {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "Refunds take five days."}
                    ])
                    .as_array()
                    .unwrap()
                    .clone(),
                )
                .unwrap(),
                justification: clarify(),
                message: "write to seed".into(),
            },
            None,
        )
        .unwrap();
    land(&mut r, "seed");
    let (s, c) = (id(&w.created["$s"]), id(&w.created["$c"]));
    let b = briefed(&r, &Scope::Canon, &[&s]);
    let made = r
        .decide(
            &writer(),
            "w",
            DecisionInput {
                parent: s.to_string(),
                statement: "Refunds stay short".into(),
                depends_on: vec![c.to_string()],
                brief: Some(b.base.token.clone()),
                ..Default::default()
            },
        )
        .unwrap_or_else(|e| panic!("decide: {e}"));
    let d = id(&made.created["$decision"]);
    let b = briefed(&r, &Scope::View("w".into()), &[&c]);
    put_briefed(
        &mut r,
        "w",
        upd(&c, "Refunds take three days."),
        clarify(),
        &b,
    );
    let p = r
        .propose(&writer(), "w", "w", Some(common::TEST_SUMMARY))
        .unwrap_or_else(|e| panic!("propose w: {e} {:#?}", e.issues));
    let version: Hash = p.id.parse().unwrap();
    let stored = r.store().proposal(&version).unwrap();
    let refresh: Vec<Change> = stored
        .changes
        .iter()
        .map(|h| r.read().reader().change(h).unwrap())
        .filter(|ch| ch.message == "refresh pins written by this proposal")
        .collect();
    assert_eq!(refresh.len(), 1, "one pin refresh");
    assert!(
        refresh[0].ops.iter().any(|op| op.block_id() == &d),
        "{:#?}",
        refresh[0].ops
    );
    let token = refresh[0]
        .links
        .briefing
        .expect("the refresh records its briefing");
    assert!(
        r.briefs().get(&token.to_string()).is_some(),
        "the refresh's briefing is registered"
    );
    assert!(
        p.issues.iter().all(|i| i.code != brief::E_BRIEF_REQUIRED),
        "{:#?}",
        p.issues
    );
    assert!(p.ready, "{:#?}", p.issues);
    assert!(p.assessment.is_some());
}

// ---- the recommended pre-scan ----

/// D-F7FGR: a list of recommended answers names each ref whose card recommends no option in
/// the order the caller gave, whether the person answered its question in an open view (its
/// `answered` mark) or not, and writes nothing.
#[test]
fn r6207_prescan_keeps_supplied_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(&dir.path().join("p"), "rdy-standard").unwrap();
    let w = put(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$n", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$t", "parent": "$n", "fields": {"title": "Ideas"}},
            {"op": "create", "type": "question", "id": "$q1", "parent": "$t", "fields": {"prompt": "Who signs off?", "options": ["Finance", "Support lead"]}},
            {"op": "create", "type": "question", "id": "$q2", "parent": "$t", "fields": {"prompt": "Who reviews?", "options": ["Finance", "Support lead"]}},
            {"op": "create", "type": "question", "id": "$q3", "parent": "$t", "fields": {"prompt": "Who pays?", "options": ["Finance", "Support lead"]}}
        ]),
        None,
    );
    land(&mut r, "seed");
    let qref = |r: &Rdy, k: &str| {
        let qid = &w.created[k];
        queue(r)
            .into_iter()
            .find(|i| i.r#ref.starts_with(&format!("{qid}@")))
            .unwrap_or_else(|| panic!("the question {k}"))
            .r#ref
    };
    let (q1, q2, q3) = (qref(&r, "$q1"), qref(&r, "$q2"), qref(&r, "$q3"));
    // the person answers q2: it waits in an open view, marked, and stays answerable
    r.answer(
        &writer(),
        PERSON,
        AnswerRequest {
            r#ref: q2.clone(),
            option: "o1".into(),
            card_hash: None,
            note: None,
            relay: RelayInput::default(),
            brief: None,
        },
    )
    .unwrap_or_else(|e| panic!("answer {q2}: {e}"));
    assert!(item_of(&r, &q2).answered.is_some(), "q2 is marked");
    assert!(item_of(&r, &q1).answered.is_none());
    for refs in [
        vec![q3.clone(), q2.clone(), q1.clone()],
        vec![q2.clone(), q1.clone(), q3.clone()],
        vec![q1.clone(), q3.clone(), q2.clone()],
    ] {
        let end = r.read().seq();
        let e = r
            .answer_all_recommended(&approver(), PERSON, &refs, &[], RelayInput::default())
            .unwrap_err();
        assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            (
                E_BAD_INPUT,
                format!("{} have no recommended option", refs.join(", ")).as_str(),
                "answer each item on its own"
            ),
            "{e:#?}"
        );
        assert_eq!(r.read().seq(), end, "nothing was written");
    }
}
