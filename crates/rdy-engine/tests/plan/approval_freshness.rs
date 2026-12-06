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
use rdy_model::assessment::AssessmentV2;
use rdy_model::foreign::{ForeignDerived, ForeignPublication, ForeignSource, ForeignVersion};
use rdy_model::*;
use rdy_store::codec;
use rdy_store::format::baseline_features;
use rdy_store::kinds;
use rdy_store::object_refs::ObjectKey;
use rdy_store::segment::{Location, seg_path};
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

// ---- r6905: where the bytes of a landing go ----
//
// Product-side log growth of a landing, measured as the store writes it: every frame of the
// write, propose, answer and land interval, read back from the segment files, and every
// assessment frame of it taken apart field by field with the store's own codec. Nothing here
// changes a product path; the pins record what today's code writes, at the verified base, and
// promise no growth law past the small fixtures they measure.

/// The header of one frame in a segment: payload length (4), kind (1), payload hash (32).
const FRAME_HEADER: u64 = 4 + 1 + 32;

/// Calls `f(raw kind, payload)` for each frame of the segments from `from` up to `to`, in log
/// order, read from the files.
fn scan_frames(store_dir: &Path, from: Location, to: Location, mut f: impl FnMut(u8, &[u8])) {
    for seg in from.segment..=to.segment {
        let bytes = std::fs::read(seg_path(store_dir, seg)).expect("a segment file");
        let end = if seg == to.segment {
            to.offset as usize
        } else {
            bytes.len()
        };
        let mut at = if seg == from.segment {
            from.offset as usize
        } else {
            0
        };
        while at < end {
            let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            let body = at + FRAME_HEADER as usize;
            f(bytes[at + 4], &bytes[body..body + len]);
            at = body + len;
        }
        assert_eq!(at, end, "frames end on the boundary");
    }
}

/// The frames and payload bytes of one logical kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct KindBytes {
    frames: u64,
    payload: u64,
}

impl KindBytes {
    /// The bytes the kind takes in the log: payloads and frame headers.
    fn physical(&self) -> u64 {
        self.payload + self.frames * FRAME_HEADER
    }
}

/// The postcard length of a value: the bytes a field of a stored record takes.
fn enc<T: serde::Serialize>(v: &T) -> usize {
    postcard::to_allocvec(v).expect("a record encodes").len()
}

/// An assessment frame taken apart: its whole stored payload, and the bytes each field of the
/// record encodes to. The fields add up to the payload but for the version prefix the container
/// adds, the `residual`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Account {
    payload: usize,
    version: u16,
    fields: BTreeMap<&'static str, usize>,
    residual: usize,
    scope_blocks: usize,
    issues: usize,
    tensions: usize,
    reach: usize,
    /// The touched documents the record stores: its coverage pages.
    pages: usize,
    /// A stored list ran to the cap (`MAX_ROWS`): what it holds may be a first part of what the
    /// version had.
    capped: bool,
}

/// The block ids an assessment stores for its scope: the touched documents and the blocks.
struct Members {
    docs: Vec<BlockId>,
    scope: Vec<BlockId>,
}

/// The fields that do not grow with the scope or its issues: identity, configuration and counts.
const FIXED_FIELDS: [&str; 9] = [
    "proposal",
    "base",
    "method",
    "pack",
    "config",
    "policy",
    "tensions_omitted",
    "suspects_omitted",
    "scope.proposal",
];

impl Account {
    /// The assessment `payload` of raw kind `raw_kind` and the version it assesses; None for a
    /// frame that does not decode (a redacted frame, for one).
    fn read(raw_kind: u8, payload: &[u8]) -> Option<(Hash, Account)> {
        Account::read_members(raw_kind, payload).map(|(h, a, _)| (h, a))
    }

    /// [`Account::read`] with the ids of the touched documents and of the scope's blocks.
    fn read_members(raw_kind: u8, payload: &[u8]) -> Option<(Hash, Account, Members)> {
        let o = codec::split(raw_kind, payload).ok()?;
        let a: AssessmentV2 = codec::decode_bounded_split(&o).ok()?;
        let mut fields: BTreeMap<&'static str, usize> = BTreeMap::new();
        fields.insert("proposal", enc(&a.proposal));
        fields.insert("base", enc(&a.base));
        fields.insert("method", enc(&a.method));
        fields.insert("pack", enc(&a.pack));
        fields.insert("config", enc(&a.config));
        fields.insert("policy", enc(&a.policy));
        fields.insert("facts", enc(&a.facts));
        fields.insert("tensions", enc(&a.tensions));
        fields.insert("tensions_omitted", enc(&a.tensions_omitted));
        fields.insert("suspects", enc(&a.suspects));
        fields.insert("suspects_omitted", enc(&a.suspects_omitted));
        fields.insert("coverage", enc(&a.coverage));
        fields.insert("confidence", enc(&a.confidence));
        fields.insert("reach", enc(&a.reach));
        fields.insert("card", enc(&a.card));
        fields.insert("scope.proposal", enc(&a.scope.proposal));
        fields.insert("scope.blocks", enc(&a.scope.blocks));
        fields.insert("issues", enc(&a.issues));
        // the foreign part is in the body of encoding 2 only
        fields.insert("foreign", if o.version == 1 { 0 } else { enc(&a.foreign) });
        let sum: usize = fields.values().sum();
        let account = Account {
            payload: payload.len(),
            version: o.version,
            residual: payload.len().checked_sub(sum)?,
            fields,
            scope_blocks: a.scope.blocks.len(),
            issues: a.issues.len(),
            tensions: a.tensions.len(),
            reach: a.reach.len(),
            pages: a.coverage.pages.len(),
            capped: [
                a.scope.blocks.len(),
                a.issues.len(),
                a.coverage.pages.len(),
                a.reach.len(),
            ]
            .contains(&rdy_model::assessment::MAX_ROWS),
        };
        let members = Members {
            docs: a.coverage.pages.iter().map(|p| p.doc.clone()).collect(),
            scope: a.scope.blocks.clone(),
        };
        Some((a.proposal, account, members))
    }

    /// The bytes of the fixed identity and configuration fields.
    fn fixed(&self) -> usize {
        FIXED_FIELDS.iter().map(|k| self.fields[k]).sum()
    }
}

/// What one landing's interval wrote: from the first frame of its write to the last of its
/// approval.
struct Measured {
    /// The sealed log delta of the interval.
    delta: u64,
    /// Frames by logical kind; the batch markers are kind `BATCH_COMMIT`.
    kinds: BTreeMap<u8, KindBytes>,
    /// Every assessment frame of the interval, in log order.
    assessments: Vec<Account>,
    /// Which of the interval's assessments the landing's record names.
    attached: Option<usize>,
}

impl Measured {
    fn kind(&self, k: u8) -> KindBytes {
        self.kinds.get(&k).copied().unwrap_or_default()
    }

    /// Every kind's physical bytes: together they are the delta.
    fn physical(&self) -> u64 {
        self.kinds.values().map(KindBytes::physical).sum()
    }

    /// The (kind, frames, payload bytes) rows, by kind.
    fn table(&self) -> Vec<(u8, u64, u64)> {
        self.kinds
            .iter()
            .map(|(k, b)| (*k, b.frames, b.payload))
            .collect()
    }

    /// The only account of the interval: one assessment frame, the landing's.
    fn assessment(&self) -> &Account {
        assert_eq!(self.assessments.len(), 1, "one assessment in the interval");
        assert_eq!(self.attached, Some(0), "the landing names it");
        &self.assessments[0]
    }
}

/// The text of claim `i` at revision `rev`: one length for every claim and revision.
fn claim_text(i: usize, rev: usize) -> String {
    format!("Claim number {i:05} holds in revision {rev}.")
}

/// The ops that create `n` claims in a section of a doc named `name` (five letters, so every
/// text has one length); claims 0 and 1 of an `open_tension` doc say the same thing, so canon
/// holds a standing duplicate-definition tension on them.
fn doc_ops(name: &str, n: usize, open_tension: bool, suffix: &str) -> Vec<Value> {
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": format!("$d{suffix}"), "fields": {"name": name, "title": name, "doc_type": "overview"}}),
        json!({"op": "create", "type": "section", "id": format!("$s{suffix}"), "parent": format!("$d{suffix}"), "fields": {"title": "Ideas"}}),
    ];
    for i in 0..n {
        let body = if open_tension && i < 2 {
            "Every shared page opens for a guest reader.".to_string()
        } else {
            // each doc its own words, so no two claims of the project say the same
            claim_text(i, 0).replacen("Claim", &name.to_uppercase(), 1)
        };
        ops.push(json!({"op": "create", "type": "claim", "id": format!("$c{i}{suffix}"), "parent": format!("$s{suffix}"), "body": body}));
    }
    ops
}

/// The shape of one measured case.
#[derive(Clone, Copy, Debug)]
struct Case {
    /// Claims in the changed document.
    n: usize,
    /// Claims each landing changes, the last ones of the document.
    changed: usize,
    /// Claims in a second document no landing touches.
    unrelated: usize,
    /// Whether canon holds an open duplicate-definition tension in the changed document.
    open_tension: bool,
}

/// Seeds `case`, then lands `repeats` times the same change shape (the last `case.changed`
/// claims, a typo each) through the person's approval, and measures each landing's whole
/// interval. A fresh project each call.
fn measure_landings(case: Case, repeats: usize) -> Vec<Measured> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("p");
    let mut r = Rdy::init(&root, "rdy-standard").unwrap();
    let store_dir = root.join(".rdy").join("store").join("segments");
    let mut ops = doc_ops("notes", case.n, case.open_tension, "");
    if case.unrelated > 0 {
        ops.extend(doc_ops("other", case.unrelated, false, "x"));
    }
    let w = put(&mut r, "seed", Value::Array(ops), None);
    if case.open_tension {
        common::answer_open_items(&mut r, &writer(), "seed");
    }
    land(&mut r, "seed");
    let claims: Vec<BlockId> = (0..case.n)
        .map(|i| id(&w.created[&format!("$c{i}")]))
        .collect();
    let mut out = Vec::new();
    for rep in 0..repeats {
        let view = format!("a{rep}");
        let from = r.store().log_end();
        let edits: Vec<Value> = (case.n - case.changed..case.n)
            .map(|i| {
                json!({"op": "update", "id": claims[i].to_string(), "body": claim_text(i, rep + 1)})
            })
            .collect();
        put(&mut r, &view, Value::Array(edits), typo());
        let p = propose(&mut r, &view);
        let shown = item_of(&r, &p.r#ref);
        let info = approve(&mut r, &p.r#ref, &shown.card_hash).expect("the approval lands");
        let landing: Hash = info.landing.expect("a landing").landing.parse().unwrap();
        let to = r.store().log_end();
        let mut kind_bytes: BTreeMap<u8, KindBytes> = BTreeMap::new();
        let mut assessments = Vec::new();
        let mut hashes = Vec::new();
        scan_frames(&store_dir, from, to, |raw, payload| {
            let logical = codec::logical_kind(raw);
            let k = kind_bytes.entry(logical).or_default();
            k.frames += 1;
            k.payload += payload.len() as u64;
            if logical == kinds::ASSESSMENT {
                assessments.push(Account::read(raw, payload).expect("an assessment").1);
                hashes.push(Hash::of(payload));
            }
        });
        let named = r.read().reader().landing(&landing).unwrap().assessment;
        let attached = named.map(|h| {
            hashes
                .iter()
                .position(|x| *x == h)
                .expect("the landing's assessment was written in its interval")
        });
        let delta = (from.segment..=to.segment)
            .map(|seg| {
                let len = if seg == to.segment {
                    to.offset
                } else {
                    std::fs::metadata(seg_path(&store_dir, seg)).unwrap().len()
                };
                len - if seg == from.segment { from.offset } else { 0 }
            })
            .sum();
        out.push(Measured {
            delta,
            kinds: kind_bytes,
            assessments,
            attached,
        });
    }
    out
}

/// The cases the tables pin: claims in the changed document, claims changed, claims in an
/// unrelated document, and whether canon holds an open tension.
const CASES: [(usize, usize, usize, bool); 12] = [
    (4, 2, 0, false),
    (8, 2, 0, false),
    (16, 2, 0, false),
    (32, 2, 0, false),
    (4, 2, 0, true),
    (8, 2, 0, true),
    (16, 2, 0, true),
    (32, 2, 0, true),
    (16, 1, 0, false),
    (16, 4, 0, false),
    (8, 2, 24, false),
    (8, 2, 24, true),
];

fn case_of(row: (usize, usize, usize, bool)) -> Case {
    Case {
        n: row.0,
        changed: row.1,
        unrelated: row.2,
        open_tension: row.3,
    }
}

/// The kinds of the log's frames that a landing's interval can write, by their numbers.
const REF_UPDATE: u8 = kinds::REF_UPDATE;
const MARKER: u8 = kinds::BATCH_COMMIT;

/// D-SDSV2: the bytes of one landing, by frame kind, as the store writes them: the whole
/// interval of write, propose, answer and land, with every assessment written in it. The kinds
/// add up to the sealed log delta once each frame's 37-byte header and the batch markers are
/// counted. The second landing at a size repeats the first but for the location numbers of the
/// ref updates and the markers, which a longer log writes in more bytes.
#[test]
fn r6905_landing_bytes_by_kind() {
    // (kind, frames, payload bytes): block 1, change 2, proposal 3, landing 4, ref update 8,
    // view op 13, batch marker 14, plan 24, assessment 25, snapshot delta 30
    let base_first: [(u8, u64, u64); 10] = [
        (1, 2, 138),
        (2, 1, 290),
        (3, 1, 110),
        (4, 1, 227),
        (8, 8, 498),
        (13, 3, 287),
        (14, 3, 108),
        (24, 2, 979),
        (25, 1, 2195),
        (30, 1, 181),
    ];
    let mut base_second = base_first;
    base_second[4].2 = 502;
    base_second[6].2 = 109;
    let mut open_second = base_second;
    open_second[4].2 = 506;
    open_second[6].2 = 111;
    open_second[8].2 = 2475;
    let base = Case {
        n: 8,
        changed: 2,
        unrelated: 0,
        open_tension: false,
    };
    let open = Case {
        open_tension: true,
        ..base
    };
    // the open tension adds two issue rows to the assessment: 280 bytes
    let mut open_first = base_first;
    open_first[8].2 = 2475;
    for (case, first, second, delta) in [
        (base, &base_first, &base_second, (5864, 5869)),
        (open, &open_first, &open_second, (6144, 6155)),
    ] {
        let ms = measure_landings(case, 2);
        assert_eq!(ms[0].table(), first.to_vec(), "{case:?} first");
        assert_eq!(ms[1].table(), second.to_vec(), "{case:?} second");
        assert_eq!((ms[0].delta, ms[1].delta), delta, "{case:?}");
        for m in &ms {
            // the kinds are the log's bytes: payloads, a header for each frame, the markers
            assert_eq!(m.physical(), m.delta, "{case:?}");
            let frames: u64 = m.kinds.values().map(|b| b.frames).sum();
            let payload: u64 = m.kinds.values().map(|b| b.payload).sum();
            assert_eq!(payload + frames * FRAME_HEADER, m.delta);
            // one marker ends each of the three batches: the write, the propose, the answer
            assert_eq!(m.kind(MARKER).frames, 3);
            // the version's assessment is written once, at propose; the landing names it
            assert_eq!(m.assessment().version, 1);
            // no tension or transition frame: the slope is not theirs
            assert_eq!(m.kind(kinds::TENSION), KindBytes::default());
            assert_eq!(m.kind(kinds::TRANSITION), KindBytes::default());
        }
        // the second landing is the first but for the location numbers
        for k in ms[0].kinds.keys() {
            if *k != REF_UPDATE && *k != MARKER {
                assert_eq!(ms[0].kind(*k), ms[1].kind(*k), "{case:?} kind {k}");
            }
            assert_eq!(ms[0].kind(*k).frames, ms[1].kind(*k).frames);
        }
        assert_eq!(ms[0].assessments, ms[1].assessments, "{case:?}");
        // the same case in a fresh project writes the same bytes
        let again = measure_landings(case, 2);
        for (a, b) in ms.iter().zip(&again) {
            assert_eq!((a.delta, a.table()), (b.delta, b.table()), "{case:?}");
            assert_eq!(a.assessments, b.assessments, "{case:?}");
        }
    }
}

/// One case's sizes: payload, scope blocks, issue rows, reach ids, issues bytes, scope bytes,
/// card bytes, confidence bytes and plan payload.
type Sizes = (usize, usize, usize, usize, usize, usize, usize, usize, u64);

/// D-SDSV2: what the assessment holds, field by field, at several document sizes. The scope is
/// each block of the changed document, the issues are each block's coverage issues, and the
/// reach holds the blocks the change plan names, a neighbor confirm for every claim beside the
/// changed one: all three grow with the document and none with the changed set or an unrelated
/// document. An open tension in canon adds its issue rows to the blocks it involves, and no
/// tension row to the record.
#[test]
fn r6905_assessment_bytes_by_field_and_document_size() {
    // per case, taken from the second landing
    #[rustfmt::skip]
    let want: [Sizes; 12] = [
        (1735, 6, 7, 4, 615, 49, 490, 200, 499),
        (2195, 10, 11, 8, 1011, 81, 490, 200, 979),
        (3117, 18, 19, 16, 1803, 145, 492, 200, 1939),
        (4957, 34, 35, 32, 3387, 273, 492, 200, 3859),
        (2015, 6, 9, 4, 895, 49, 490, 200, 499),
        (2475, 10, 13, 8, 1291, 81, 490, 200, 979),
        (3397, 18, 21, 16, 2083, 145, 492, 200, 1939),
        (5237, 34, 37, 32, 3667, 273, 492, 200, 3859),
        (3017, 18, 19, 16, 1803, 145, 491, 101, 1159),
        (3315, 18, 19, 16, 1803, 145, 492, 398, 3139),
        (2195, 10, 11, 8, 1011, 81, 490, 200, 979),
        (2475, 10, 13, 8, 1291, 81, 490, 200, 979),
    ];
    for (row, want) in CASES.into_iter().zip(want) {
        let case = case_of(row);
        let ms = measure_landings(case, 2);
        // the first landing at a size writes the record the second does
        assert_eq!(ms[0].assessments, ms[1].assessments, "{case:?}");
        let m = &ms[1];
        let a = m.assessment();
        let got = (
            a.payload,
            a.scope_blocks,
            a.issues,
            a.reach,
            a.fields["issues"],
            a.fields["scope.blocks"],
            a.fields["card"],
            a.fields["confidence"],
            m.kind(kinds::PLAN).payload,
        );
        assert_eq!(got, want, "{case:?}");
        // the fields and the version prefix are the payload, and no tension row is stored
        assert_eq!(a.fields.values().sum::<usize>() + a.residual, a.payload);
        assert_eq!((a.version, a.residual, a.tensions), (1, 2, 0));
        // the frame is its payload and a header
        assert_eq!(
            m.kind(kinds::ASSESSMENT).physical(),
            a.payload as u64 + FRAME_HEADER
        );
        // what does not move with the document: identity, configuration, counts, facts,
        // coverage scores
        assert_eq!(a.fixed(), 215);
        for (field, bytes) in [
            ("proposal", 32),
            ("base", 33),
            ("method", 1),
            ("pack", 51),
            ("config", 32),
            ("policy", 32),
            ("facts", 92),
            ("tensions", 1),
            ("tensions_omitted", 1),
            ("suspects", 1),
            ("suspects_omitted", 1),
            ("coverage", 37),
            ("scope.proposal", 32),
            ("foreign", 0),
        ] {
            assert_eq!(a.fields[field], bytes, "{case:?} {field}");
        }
        // what moves with it: a block id is 8 bytes in the scope and in the reach, and each
        // block adds 99 bytes of issues (the open tension adds two rows of 140 bytes)
        assert_eq!(a.fields["scope.blocks"], 1 + 8 * (case.n + 2));
        assert_eq!(a.fields["reach"], 1 + 8 * case.n);
        let tension_rows = if case.open_tension { 280 } else { 0 };
        assert_eq!(a.fields["issues"], 99 * case.n + 219 + tension_rows);
        assert_eq!(a.issues, case.n + 3 + 2 * usize::from(case.open_tension));
        // the plan grows with the document too: 120 bytes for each claim beside the changed
        // ones, in the two frames it is written in, at two changed claims
        if case.changed == 2 {
            assert_eq!(m.kind(kinds::PLAN).payload, 120 * case.n as u64 + 19);
        }
    }
    // the slope of the review's probe: at two changed claims, each claim of the document adds
    // 115 bytes to the assessment (8 of scope, 8 of reach, 99 of issues) and 120 to the plan
    let at = |n: usize| {
        let ms = measure_landings(case_of((n, 2, 0, false)), 2);
        (ms[1].assessment().payload, ms[1].kind(kinds::PLAN).payload)
    };
    let (a16, p16) = at(16);
    let (a32, p32) = at(32);
    assert_eq!((a32 - a16, p32 - p16), (16 * 115, 16 * 120));
}

/// D-SDSV2: the counts the record holds. The scope is the blocks of each document the version
/// touches and every block of such a document counts, changed or not; a document no landing
/// touches adds no scope block and no issue. The record's tension list is empty for a canon
/// tension the version does not involve, while the tension's issues are in the issue list.
#[test]
fn r6905_assessment_scope_and_issue_counts() {
    for (n, changed) in [(4, 1), (8, 2), (16, 4)] {
        let base = measure_landings(case_of((n, changed, 0, false)), 2);
        let other = measure_landings(case_of((n, changed, 24, false)), 2);
        let open = measure_landings(case_of((n, changed, 0, true)), 2);
        for rep in 0..2 {
            let (b, o, t) = (
                base[rep].assessment(),
                other[rep].assessment(),
                open[rep].assessment(),
            );
            // a doc, a section and each claim are the scope; each of them and three more
            // rows are issues
            assert_eq!((b.scope_blocks, b.issues), (n + 2, n + 3), "n {n}");
            // an unrelated document of 24 claims changes nothing the record holds
            assert_eq!(o, b, "n {n} rep {rep}");
            assert!(
                other[rep].delta.abs_diff(base[rep].delta) < 16,
                "only the location numbers of the log differ"
            );
            // an open tension on two claims adds an issue row to each, and no tension row
            assert_eq!((t.scope_blocks, t.issues, t.tensions), (n + 2, n + 5, 0));
            assert_eq!(t.fields["tensions"], b.fields["tensions"]);
            assert_eq!(t.fields["scope.blocks"], b.fields["scope.blocks"]);
            assert_eq!(t.fields["issues"] - b.fields["issues"], 280);
        }
    }
}

/// D-SDSV2: the fields, the version prefix and the frame header are every byte of an
/// assessment's frame, and the frames of the interval and the batch markers are every byte of
/// the log delta.
#[test]
fn r6905_assessment_accounting_reconciles() {
    for row in [CASES[1], CASES[5]] {
        let case = case_of(row);
        for m in measure_landings(case, 2) {
            let a = m.assessment();
            let field_bytes: usize = a.fields.values().sum();
            assert_eq!(field_bytes + a.residual, a.payload, "{case:?}");
            // the residual is the two bytes of the encoding's version
            assert_eq!(a.residual, 2);
            // the grouped fields: fixed identity and configuration, the lists that grow, the
            // rest
            let growing: usize = ["scope.blocks", "issues", "reach"]
                .iter()
                .map(|k| a.fields[k])
                .sum();
            let rest: usize = [
                "facts",
                "coverage",
                "confidence",
                "card",
                "tensions",
                "suspects",
            ]
            .iter()
            .map(|k| a.fields[k])
            .sum();
            assert_eq!(
                a.fixed() + growing + rest + a.fields["foreign"],
                field_bytes
            );
            // every kind's physical bytes, headers and markers included, are the delta
            assert_eq!(m.physical(), m.delta);
            let others: u64 = m
                .kinds
                .iter()
                .filter(|(k, _)| **k != kinds::ASSESSMENT)
                .map(|(_, b)| b.physical())
                .sum();
            assert_eq!(
                others + a.payload as u64 + FRAME_HEADER,
                m.delta,
                "{case:?}"
            );
            // the assessment's share of the delta, in tenths of a percent
            let share = (a.payload as u64 + FRAME_HEADER) * 1000 / m.delta;
            assert_eq!(share, if case.open_tension { 408 } else { 380 }, "{case:?}");
        }
    }
}

// ---- the census ----

/// The log's frames by the kind name this rdy gives them.
fn kind_name(k: u8) -> String {
    let names = [
        (kinds::BLOCK, "BLOCK"),
        (kinds::CHANGE, "CHANGE"),
        (kinds::PROPOSAL, "PROPOSAL"),
        (kinds::LANDING, "LANDING"),
        (kinds::SNAPSHOT, "SNAPSHOT"),
        (kinds::BLOB_CHUNK, "BLOB_CHUNK"),
        (kinds::BLOB_MANIFEST, "BLOB_MANIFEST"),
        (kinds::REF_UPDATE, "REF_UPDATE"),
        (kinds::TAG, "TAG"),
        (kinds::ANSWER, "ANSWER"),
        (kinds::SIGNATURE, "SIGNATURE"),
        (kinds::VIEW_OP, "VIEW_OP"),
        (kinds::BATCH_COMMIT, "BATCH_COMMIT"),
        (kinds::INTENT, "INTENT"),
        (kinds::ALT_SET, "ALT_SET"),
        (kinds::REVIEW, "REVIEW"),
        (kinds::TENSION, "TENSION"),
        (kinds::TRANSITION, "TRANSITION"),
        (kinds::REDACTION, "REDACTION"),
        (kinds::REDACTION_RESIDUE, "REDACTION_RESIDUE"),
        (kinds::REDACTION_APPLY, "REDACTION_APPLY"),
        (kinds::REDACTION_CARRIED, "REDACTION_CARRIED"),
        (kinds::PLAN, "PLAN"),
        (kinds::ASSESSMENT, "ASSESSMENT"),
        (kinds::DISPUTE, "DISPUTE"),
        (kinds::DISPUTE_RESOLUTION, "DISPUTE_RESOLUTION"),
        (kinds::CHECK_REQUEST, "CHECK_REQUEST"),
        (kinds::FOREIGN, "FOREIGN"),
        (kinds::SNAPSHOT_DELTA, "SNAPSHOT_DELTA"),
    ];
    names
        .iter()
        .find(|(n, _)| *n == k)
        .map_or_else(|| format!("KIND_{k}"), |(_, name)| (*name).to_string())
}

/// Count, sum, minimum, quartile-ish cuts and maximum of `v`.
fn distribution(mut v: Vec<u64>) -> Value {
    v.sort_unstable();
    let at = |p: usize| v.get((v.len().saturating_sub(1) * p) / 100).copied();
    json!({
        "count": v.len(),
        "sum": v.iter().sum::<u64>(),
        "min": v.first(),
        "p50": at(50),
        "p90": at(90),
        "p99": at(99),
        "max": v.last(),
    })
}

/// The least-squares line of `points` as (intercept, slope), or None for fewer than two
/// distinct x.
fn fit(points: &[(f64, f64)]) -> Option<(f64, f64)> {
    let n = points.len() as f64;
    let sx: f64 = points.iter().map(|p| p.0).sum();
    let sy: f64 = points.iter().map(|p| p.1).sum();
    let sxx: f64 = points.iter().map(|p| p.0 * p.0).sum();
    let sxy: f64 = points.iter().map(|p| p.0 * p.1).sum();
    let d = n * sxx - sx * sx;
    (n >= 2.0 && d != 0.0).then(|| ((sy * sxx - sx * sxy) / d, (n * sxy - sx * sy) / d))
}

/// A block version's parent and whether it is a document.
type BlockMeta = (Option<BlockId>, bool);

/// Every proposal version of a log: its id to its `stable` and `prev`.
type Proposals = BTreeMap<Hash, (Option<Hash>, Option<Hash>)>;

/// The first version of the proposal `version` belongs to: its `stable` when it names one, else
/// the `prev` chain walked to its start. A version with no proposal frame is its own root.
fn lineage_root(proposals: &Proposals, version: Hash) -> Hash {
    let mut cur = version;
    for _ in 0..=proposals.len() {
        match proposals.get(&cur) {
            Some((Some(stable), _)) => return *stable,
            Some((None, Some(prev))) => cur = *prev,
            _ => return cur,
        }
    }
    cur
}

/// The size of the documents an assessment touched, measured in a recorded state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DocStats {
    /// `measured`, `differs` (a document's size is not its scope count), `capped` (a stored
    /// list ran to the cap) or `unavailable` (no state or no stored scope to measure against).
    status: &'static str,
    /// Touched documents found in the state.
    measured_docs: usize,
    /// Stored documents the state does not hold.
    docs_missing: u64,
    /// The blocks of the touched documents, summed, and of the largest.
    total: u64,
    largest: u64,
    /// Scope blocks in a touched document, in no document, and not in the state.
    scope_in_docs: u64,
    scope_outside: u64,
    scope_not_in_state: u64,
    /// Touched documents whose measured size is not the scope blocks the record holds of it.
    differing: u64,
    /// Blocks whose version could not be read.
    unreadable_blocks: u64,
}

impl DocStats {
    fn unavailable() -> DocStats {
        DocStats {
            status: "unavailable",
            ..DocStats::default()
        }
    }

    fn json(&self) -> Value {
        json!({
            "status": self.status,
            "touched_documents": self.measured_docs,
            "documents_missing": self.docs_missing,
            "document_blocks": self.total,
            "largest_document_blocks": self.largest,
            "scope_in_documents": self.scope_in_docs,
            "scope_outside_documents": self.scope_outside,
            "scope_not_in_state": self.scope_not_in_state,
            "documents_differing_from_scope": self.differing,
            "unreadable_blocks": self.unreadable_blocks,
        })
    }
}

/// The documents of `members` measured in `state` (block id to version): a document's size is
/// the blocks under it, not crossing into a document under it (a page, as the assessment builds
/// its scope), counted from `state` alone. `meta` gives a version's parent and whether it is a
/// document; None for a version that cannot be read.
fn doc_stats(
    state: &BTreeMap<BlockId, Hash>,
    meta: &mut dyn FnMut(&Hash) -> Option<BlockMeta>,
    members: &Members,
    capped: bool,
) -> DocStats {
    let mut s = DocStats::default();
    let mut parent: BTreeMap<&BlockId, BlockMeta> = BTreeMap::new();
    for (id, version) in state {
        match meta(version) {
            Some(m) => {
                parent.insert(id, m);
            }
            None => s.unreadable_blocks += 1,
        }
    }
    let mut children: BTreeMap<&BlockId, Vec<&BlockId>> = BTreeMap::new();
    for (id, (p, is_doc)) in &parent {
        if let (Some(p), false) = (p, is_doc)
            && let Some((k, _)) = parent.get_key_value(p)
        {
            children.entry(k).or_default().push(id);
        }
    }
    let mut size: BTreeMap<&BlockId, u64> = BTreeMap::new();
    for d in &members.docs {
        let Some((key, _)) = parent.get_key_value(d) else {
            s.docs_missing += 1;
            continue;
        };
        let (mut stack, mut n) = (vec![*key], 0u64);
        while let Some(b) = stack.pop() {
            n += 1;
            stack.extend(children.get(b).into_iter().flatten().copied());
            if n > parent.len() as u64 {
                break;
            }
        }
        size.insert(key, n);
        s.measured_docs += 1;
        s.total += n;
        s.largest = s.largest.max(n);
    }
    let mut in_doc: BTreeMap<&BlockId, u64> = BTreeMap::new();
    for b in &members.scope {
        let Some((mut cur, _)) = parent.get_key_value(b) else {
            s.scope_not_in_state += 1;
            continue;
        };
        let mut doc = None;
        for _ in 0..=parent.len() {
            let (p, is_doc) = &parent[cur];
            if *is_doc {
                doc = Some(cur);
                break;
            }
            match p.as_ref().and_then(|p| parent.get_key_value(p)) {
                Some((next, _)) => cur = next,
                None => break,
            }
        }
        match doc {
            Some(d) => {
                s.scope_in_docs += 1;
                *in_doc.entry(d).or_default() += 1;
            }
            None => s.scope_outside += 1,
        }
    }
    s.differing = size
        .iter()
        .filter(|(d, n)| in_doc.get(*d).copied().unwrap_or(0) != **n)
        .count() as u64;
    s.status = if capped {
        "capped"
    } else if s.differing > 0 || s.docs_missing > 0 || s.scope_not_in_state > 0 {
        "differs"
    } else {
        "measured"
    };
    s
}

#[test]
fn r6905_census_lineage_roots_follow_stable_and_prev() {
    let h = |n: u8| Hash::of(&[n]);
    let mut p: Proposals = BTreeMap::new();
    p.insert(h(1), (None, None));
    p.insert(h(2), (Some(h(1)), Some(h(1))));
    p.insert(h(3), (Some(h(1)), Some(h(2))));
    // a version that names only its prev still reaches the first version
    p.insert(h(4), (None, Some(h(3))));
    p.insert(h(9), (None, None));
    for v in [1, 2, 3, 4] {
        assert_eq!(lineage_root(&p, h(v)), h(1));
    }
    assert_eq!(lineage_root(&p, h(9)), h(9));
    // no proposal frame: its own root; a prev loop ends
    assert_eq!(lineage_root(&p, h(77)), h(77));
    p.insert(h(5), (None, Some(h(6))));
    p.insert(h(6), (None, Some(h(5))));
    let _ = lineage_root(&p, h(5));
}

#[test]
fn r6905_census_document_size_is_measured_apart_from_the_scope() {
    let bid = |s: &str| id(&format!("c-{:0>5}", s.to_uppercase()));
    let v = |n: u8| Hash::of(&[n]);
    // doc A: a1, a2, and a doc B under it with b1; doc C: c1; x is in no doc
    let rows: [(&str, Option<&str>, bool); 9] = [
        ("A", None, true),
        ("a1", Some("A"), false),
        ("a2", Some("A"), false),
        ("B", Some("A"), true),
        ("b1", Some("B"), false),
        ("C", None, true),
        ("c1", Some("C"), false),
        ("x", None, false),
        ("c2", Some("C"), false),
    ];
    let mut state = BTreeMap::new();
    let mut by_version: BTreeMap<Hash, BlockMeta> = BTreeMap::new();
    for (i, (name, parent, is_doc)) in rows.iter().enumerate() {
        state.insert(bid(name), v(i as u8));
        by_version.insert(v(i as u8), (parent.map(bid), *is_doc));
    }
    let mut meta = |h: &Hash| by_version.get(h).cloned();
    // the scope the assessment keeps for A and C, and x: exactly the pages
    let scope = |names: &[&str]| names.iter().map(|n| bid(n)).collect::<Vec<_>>();
    let exact = Members {
        docs: scope(&["A", "C"]),
        scope: scope(&["A", "a1", "a2", "C", "c1", "c2", "x"]),
    };
    let s = doc_stats(&state, &mut meta, &exact, false);
    // A holds A, a1, a2 (B is a page of its own); C holds C, c1, c2
    assert_eq!((s.measured_docs, s.total, s.largest), (2, 6, 3));
    assert_eq!(
        (s.scope_in_docs, s.scope_outside, s.scope_not_in_state),
        (6, 1, 0)
    );
    assert_eq!((s.differing, s.status), (0, "measured"));
    // a scope short of a document (a block the record dropped) differs from the size
    let short = Members {
        docs: scope(&["A", "C"]),
        scope: scope(&["A", "a1", "C", "c1", "c2", "gh05t"]),
    };
    let s = doc_stats(&state, &mut meta, &short, false);
    assert_eq!((s.total, s.differing, s.scope_not_in_state), (6, 1, 1));
    assert_eq!(s.status, "differs");
    // a stored list at the cap says so, and a missing document is counted
    let gone = Members {
        docs: scope(&["A", "Z"]),
        scope: scope(&["A", "a1", "a2"]),
    };
    let s = doc_stats(&state, &mut meta, &gone, false);
    assert_eq!((s.measured_docs, s.docs_missing, s.differing), (1, 1, 0));
    assert_eq!(s.status, "differs");
    assert_eq!(doc_stats(&state, &mut meta, &gone, true).status, "capped");
    assert_eq!(DocStats::unavailable().status, "unavailable");
}

/// D-SDSV2, bench evidence: the stored assessment bytes of each landing in a production dump,
/// read-only. Run it where the dump is, and keep its output private:
///
/// `RDY_R6905_DUMP=<full dump>[:<increment>...] [RDY_R6905_OUT=<json file>] cargo test -p
/// rdy-engine --test plan r6905_census -- --ignored --nocapture`
///
/// It loads the chain into a copy in a temporary directory and opens that copy for reading;
/// the dump, and any project, are never written, and no proposal is written to the copy. Every
/// frame of the copy's log is counted by kind, and each ASSESSMENT frame is decoded with the
/// store's codec and its fields counted as the pins above count them.
///
/// Attribution runs through the proposal lineage: a landing owns the lineage (`Proposal.stable`,
/// else the `prev` chain) of the version it landed and the version it approved, and every
/// assessment frame of any version of it is that landing's, so a refreshed or revised proposal
/// is counted whole. Three sides are kept apart: the landing's final record (the one its
/// `LandingRecord` names, which product writers leave empty, else the last assessment of its
/// approved version, else the last of its lineage), every frame of the lineage, and its
/// distinct records. A lineage no landing owns is unlanded (and a version with no proposal frame
/// is told apart from it). Document sizes are measured in the state each landing recorded, from
/// the block tree alone, beside the stored scope counts and the touched-document count, with
/// `differs`, `capped` and `unavailable` marks where the two cannot be matched. Nothing is
/// generated and nothing stands in for a missing record; a frame that does not decode is
/// counted and left out of the fields. The size pass reads every block of each landing's state
/// (a block version once), so on a large log it is the slow step.
#[test]
#[ignore = "bench evidence, not a correctness pin: needs RDY_R6905_DUMP, the dump chain of a production census"]
fn r6905_census_assessment_bytes_per_landing() {
    let chain: Vec<std::path::PathBuf> = std::env::split_paths(
        &std::env::var_os("RDY_R6905_DUMP")
            .expect("RDY_R6905_DUMP names the dump chain: the full dump, then its increments"),
    )
    .collect();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("census");
    std::fs::create_dir_all(&root).unwrap();
    let loaded = rdy_engine::load::load_chain(&chain, &root, None)
        .unwrap_or_else(|e| panic!("load the dump into the isolated copy: {e}"));
    let rdy = Rdy::open_source_read_only(&root).unwrap();
    let end = rdy.store().log_end();
    let store_dir = root.join(".rdy").join("store").join("segments");
    let origin = Location {
        segment: 0,
        offset: 0,
    };

    struct Landing {
        seq: u64,
        hash: Hash,
        version: Hash,
        approved: Option<Hash>,
        assessment: Option<Hash>,
    }
    struct Occurrence {
        seq: u64,
        hash: Hash,
        version: Hash,
        account: Account,
    }
    let mut totals: BTreeMap<u8, KindBytes> = BTreeMap::new();
    // every ASSESSMENT frame, in log order
    let mut occurrences: Vec<Occurrence> = Vec::new();
    let mut undecodable_assessments = 0u64;
    let mut landings: Vec<Landing> = Vec::new();
    let mut undecodable_landings = 0u64;
    // every proposal version: its id to (stable, prev), the lineage a revision keeps
    let mut proposals: Proposals = BTreeMap::new();
    let mut undecodable_proposals = 0u64;
    let mut seq = 0u64;
    scan_frames(&store_dir, origin, end, |raw, payload| {
        seq += 1;
        let kind = codec::logical_kind(raw);
        let k = totals.entry(kind).or_default();
        k.frames += 1;
        k.payload += payload.len() as u64;
        if kind == kinds::ASSESSMENT {
            match Account::read(raw, payload) {
                Some((version, account)) => occurrences.push(Occurrence {
                    seq,
                    hash: Hash::of(payload),
                    version,
                    account,
                }),
                None => undecodable_assessments += 1,
            }
        } else if kind == kinds::PROPOSAL {
            let record = codec::split(raw, payload)
                .ok()
                .and_then(|o| codec::decode_bounded_split::<Proposal>(&o).ok());
            match record {
                Some(p) => {
                    proposals.insert(Hash::of(payload), (p.stable, p.prev));
                }
                None => undecodable_proposals += 1,
            }
        } else if kind == kinds::LANDING {
            let record = codec::split(raw, payload)
                .ok()
                .and_then(|o| codec::decode_bounded_split::<LandingRecord>(&o).ok());
            match record {
                Some(l) => landings.push(Landing {
                    seq,
                    hash: Hash::of(payload),
                    version: l.proposal,
                    approved: l.approved_version,
                    assessment: l.assessment,
                }),
                None => undecodable_landings += 1,
            }
        }
    });
    let log_bytes: u64 = totals.values().map(KindBytes::physical).sum();

    // attribution: a landing owns the proposal lineage of the version it landed and of the
    // version it approved; every assessment of any version of that lineage is its own
    let mut lineage_landings: BTreeMap<Hash, Vec<usize>> = BTreeMap::new();
    for (i, l) in landings.iter().enumerate() {
        let roots: std::collections::BTreeSet<Hash> = [Some(l.version), l.approved]
            .into_iter()
            .flatten()
            .map(|v| lineage_root(&proposals, v))
            .collect();
        for r in roots {
            lineage_landings.entry(r).or_default().push(i);
        }
    }
    let named: std::collections::BTreeSet<Hash> =
        landings.iter().filter_map(|l| l.assessment).collect();
    let mut attributed: Vec<Vec<usize>> = vec![Vec::new(); landings.len()];
    // occurrences of a lineage no landing owns; a version with no proposal frame is told apart
    let (mut unlanded, mut unlanded_no_proposal) = (Vec::new(), Vec::new());
    let (mut after_landing, mut named_elsewhere) = (0u64, 0u64);
    for (oi, o) in occurrences.iter().enumerate() {
        match lineage_landings.get(&lineage_root(&proposals, o.version)) {
            Some(owners) => {
                // the first landing of the lineage written after the frame, else its last
                let owner = owners
                    .iter()
                    .copied()
                    .find(|&i| landings[i].seq > o.seq)
                    .unwrap_or_else(|| {
                        after_landing += 1;
                        *owners.last().unwrap()
                    });
                if named.contains(&o.hash) && landings[owner].assessment != Some(o.hash) {
                    named_elsewhere += 1;
                }
                attributed[owner].push(oi);
            }
            None if proposals.contains_key(&o.version) => unlanded.push(oi),
            None => unlanded_no_proposal.push(oi),
        }
    }
    let by_hash: BTreeMap<Hash, usize> = occurrences
        .iter()
        .enumerate()
        .map(|(i, o)| (o.hash, i))
        .collect();
    // the final assessment of a landing: the record its LandingRecord names (every product
    // writer leaves it empty), else the last one of the version it approved, else the last of
    // the lineage
    let mut attached_missing = 0u64;
    let mut finals: Vec<Option<(usize, &'static str)>> = Vec::new();
    for (i, l) in landings.iter().enumerate() {
        let named_one = l.assessment.and_then(|h| {
            let found = by_hash.get(&h).copied();
            attached_missing += u64::from(found.is_none());
            found
        });
        let of_version = attributed[i].iter().rev().copied().find(|&oi| {
            [Some(l.version), l.approved]
                .into_iter()
                .flatten()
                .any(|v| v == occurrences[oi].version)
        });
        finals.push(
            named_one
                .map(|oi| (oi, "record"))
                .or(of_version.map(|oi| (oi, "approved_version")))
                .or(attributed[i].last().map(|&oi| (oi, "lineage"))),
        );
    }

    // pass 2, for the finals only: the touched documents and scope blocks each stores
    let wanted: std::collections::BTreeSet<Hash> = finals
        .iter()
        .flatten()
        .map(|(oi, _)| occurrences[*oi].hash)
        .collect();
    let mut members: BTreeMap<Hash, Members> = BTreeMap::new();
    scan_frames(&store_dir, origin, end, |raw, payload| {
        if codec::logical_kind(raw) == kinds::ASSESSMENT {
            let h = Hash::of(payload);
            if wanted.contains(&h)
                && let Some((_, _, m)) = Account::read_members(raw, payload)
            {
                members.insert(h, m);
            }
        }
    });
    // document sizes, measured in the state each landing recorded: no assessment field is used
    // for a size
    let reader = rdy.store();
    let mut metas: BTreeMap<Hash, Option<BlockMeta>> = BTreeMap::new();
    let mut meta = |v: &Hash| -> Option<BlockMeta> {
        metas
            .entry(*v)
            .or_insert_with(|| {
                reader
                    .get_block(v)
                    .ok()
                    .map(|b| (b.parent, b.block_type == rdy_model::tree::DOC))
            })
            .clone()
    };
    let mut docs: Vec<DocStats> = Vec::new();
    for (i, l) in landings.iter().enumerate() {
        let stats = match (finals[i], reader.snapshot_at(&l.hash)) {
            (Some((oi, _)), Ok(state)) => members
                .get(&occurrences[oi].hash)
                .map(|m| doc_stats(&state.blocks, &mut meta, m, occurrences[oi].account.capped)),
            _ => None,
        };
        docs.push(stats.unwrap_or_else(DocStats::unavailable));
    }

    let landed_occurrences: usize = attributed.iter().map(Vec::len).sum();
    assert_eq!(
        landed_occurrences + unlanded.len() + unlanded_no_proposal.len(),
        occurrences.len(),
        "every decoded assessment is attributed to a landing or reported unlanded"
    );
    let bytes_of = |ix: &[usize]| {
        let mut k = KindBytes::default();
        for &oi in ix {
            k.frames += 1;
            k.payload += occurrences[oi].account.payload as u64;
        }
        k
    };
    let bytes =
        |k: &KindBytes| json!({"frames": k.frames, "payload": k.payload, "physical": k.physical()});
    // per-field contributions
    let field_totals = |accounts: &[&Account]| {
        let mut sum: BTreeMap<&str, u64> = BTreeMap::new();
        let mut payload = 0u64;
        for a in accounts {
            payload += a.payload as u64;
            *sum.entry("residual").or_default() += a.residual as u64;
            for (k, v) in &a.fields {
                *sum.entry(*k).or_default() += *v as u64;
            }
        }
        let share: BTreeMap<&str, f64> = sum
            .iter()
            .map(|(k, v)| {
                (
                    *k,
                    if payload == 0 {
                        0.0
                    } else {
                        *v as f64 / payload as f64
                    },
                )
            })
            .collect();
        json!({"payload": payload, "bytes": sum, "share": share})
    };
    let acct = |oi: &usize| &occurrences[*oi].account;
    let distinct_of = |ix: &[usize]| -> Vec<usize> {
        let mut seen = std::collections::BTreeSet::new();
        ix.iter()
            .copied()
            .filter(|&oi| seen.insert(occurrences[oi].hash))
            .collect()
    };
    // one measure per landing: the final record, every frame of the lineage, and its distinct
    // records
    struct Row {
        landing: Hash,
        final_ix: Option<usize>,
        final_source: &'static str,
        all: Vec<usize>,
        distinct: Vec<usize>,
        versions: usize,
    }
    let rows: Vec<Row> = landings
        .iter()
        .enumerate()
        .map(|(i, l)| Row {
            landing: l.hash,
            final_ix: finals[i].map(|f| f.0),
            final_source: finals[i].map_or("none", |f| f.1),
            all: attributed[i].clone(),
            distinct: distinct_of(&attributed[i]),
            versions: attributed[i]
                .iter()
                .map(|&oi| occurrences[oi].version)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
        })
        .collect();
    let payload_of = |ix: &[usize]| ix.iter().map(|oi| acct(oi).payload as u64).sum::<u64>();
    let frame_of = |ix: &[usize]| payload_of(ix) + ix.len() as u64 * FRAME_HEADER;
    let accounts_of = |ix: &[usize]| ix.iter().map(acct).collect::<Vec<_>>();
    let finals_ix: Vec<usize> = rows.iter().filter_map(|r| r.final_ix).collect();
    let all_ix: Vec<usize> = rows.iter().flat_map(|r| r.all.iter().copied()).collect();
    let distinct_ix: Vec<usize> = rows
        .iter()
        .flat_map(|r| r.distinct.iter().copied())
        .collect();
    let landing_side = |per_landing: Vec<(u64, u64)>, ix: &[usize]| {
        json!({
            "payload": distribution(per_landing.iter().map(|p| p.0).collect()),
            "frame": distribution(per_landing.iter().map(|p| p.1).collect()),
            "fields": field_totals(&accounts_of(ix)),
        })
    };
    let measured = |d: &DocStats| d.status != "unavailable";
    let fit_of = |x: &dyn Fn(usize) -> Option<f64>| {
        let points: Vec<(f64, f64)> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| Some((x(i)?, payload_of(&r.all) as f64)))
            .collect();
        fit(&points).map(|(a, b)| json!({"intercept": a, "slope": b, "points": points.len()}))
    };
    let final_points: Vec<(f64, f64)> = rows
        .iter()
        .filter_map(|r| r.final_ix.map(|oi| acct(&oi)))
        .map(|a| (a.scope_blocks as f64, a.payload as f64))
        .collect();
    let mut status_counts: BTreeMap<&str, u64> = BTreeMap::new();
    for d in &docs {
        *status_counts.entry(d.status).or_default() += 1;
    }
    let mut largest: Vec<usize> = (0..rows.len()).collect();
    largest.sort_by_key(|&i| std::cmp::Reverse(payload_of(&rows[i].all)));
    let largest: Vec<Value> = largest
        .iter()
        .take(10)
        .map(|&i| {
            let r = &rows[i];
            json!({
                "landing": r.landing.to_string(),
                "lineage_payload": payload_of(&r.all),
                "lineage_frame": frame_of(&r.all),
                "lineage_frames": r.all.len(),
                "lineage_distinct": r.distinct.len(),
                "versions_assessed": r.versions,
                "final": r.final_ix.map(|oi| json!({
                    "source": r.final_source,
                    "payload": acct(&oi).payload,
                    "scope_blocks": acct(&oi).scope_blocks,
                    "issues": acct(&oi).issues,
                    "tensions": acct(&oi).tensions,
                    "reach": acct(&oi).reach,
                    "fields": acct(&oi).fields,
                    "residual": acct(&oi).residual,
                })),
                "documents": docs[i].json(),
            })
        })
        .collect();
    let kinds_json: BTreeMap<String, Value> = totals
        .iter()
        .map(|(k, b)| (kind_name(*k), json!({"frames": b.frames, "payload": b.payload, "framing": b.frames * FRAME_HEADER, "physical": b.physical()})))
        .collect();
    let assessment_frames = totals.get(&kinds::ASSESSMENT).copied().unwrap_or_default();
    let final_sources: BTreeMap<&str, u64> = rows.iter().fold(BTreeMap::new(), |mut m, r| {
        *m.entry(r.final_source).or_default() += 1;
        m
    });
    let doc_stat = |f: &dyn Fn(&DocStats) -> u64| {
        distribution(docs.iter().filter(|d| measured(d)).map(f).collect())
    };
    let census = json!({
        "attribution": "a landing owns the proposal lineage (Proposal.stable, else the prev chain) of the version it landed and the version it approved; every ASSESSMENT frame of any version of that lineage is attributed to the lineage's first landing written after the frame (else its last). A lineage with no landing is unlanded. The final record of a landing is the one its LandingRecord names, else the last assessment of its approved version, else the last of its lineage. Document sizes are measured in the landing's own recorded state, apart from every assessment field.",
        "loaded": {
            "dump_format": loaded.dump_format,
            "batches": loaded.batches,
            "frames": loaded.frames,
            "landings": loaded.landings,
            "warnings": loaded.warnings.len(),
        },
        "log": {
            "end": [end.segment, end.offset],
            "frames": totals.values().map(|b| b.frames).sum::<u64>(),
            "physical_bytes": log_bytes,
            "kinds": kinds_json,
        },
        "assessment_frames": {
            "occurrences": bytes(&assessment_frames),
            "decoded": occurrences.len(),
            "undecodable": undecodable_assessments,
            "proposals_undecodable": undecodable_proposals,
            "distinct": by_hash.len(),
            "attributed_to_a_landing": bytes(&bytes_of(&all_ix)),
            "attributed_after_the_landing": after_landing,
            "named_by_a_landing_but_attributed_elsewhere": named_elsewhere,
            "unlanded_never_landed": bytes(&bytes_of(&unlanded)),
            "unlanded_version_has_no_proposal_frame": bytes(&bytes_of(&unlanded_no_proposal)),
            "share_of_log": assessment_frames.physical() as f64 / log_bytes.max(1) as f64,
            "unlanded_fields": field_totals(&accounts_of(&unlanded)),
        },
        "landings": {
            "records": landings.len(),
            "undecodable": undecodable_landings,
            "with_assessment_named": landings.iter().filter(|l| l.assessment.is_some()).count(),
            "assessment_named_not_in_log": attached_missing,
            "final_source": final_sources,
            "with_no_assessment_in_lineage": rows.iter().filter(|r| r.all.is_empty()).count(),
            "several_landings_share_a_lineage": lineage_landings.values().filter(|v| v.len() > 1).count(),
        },
        "per_landing": {
            "final": landing_side(
                rows.iter().filter_map(|r| r.final_ix).map(|oi| (acct(&oi).payload as u64, acct(&oi).payload as u64 + FRAME_HEADER)).collect(),
                &finals_ix,
            ),
            "lineage_occurrences": landing_side(
                rows.iter().map(|r| (payload_of(&r.all), frame_of(&r.all))).collect(),
                &all_ix,
            ),
            "lineage_distinct": landing_side(
                rows.iter().map(|r| (payload_of(&r.distinct), frame_of(&r.distinct))).collect(),
                &distinct_ix,
            ),
            "frames_per_landing": distribution(rows.iter().map(|r| r.all.len() as u64).collect()),
            "versions_assessed": distribution(rows.iter().map(|r| r.versions as u64).collect()),
            "stored_counts_of_the_final": {
                "scope_blocks": distribution(rows.iter().filter_map(|r| r.final_ix).map(|oi| acct(&oi).scope_blocks as u64).collect()),
                "issues": distribution(rows.iter().filter_map(|r| r.final_ix).map(|oi| acct(&oi).issues as u64).collect()),
                "tension_rows": distribution(rows.iter().filter_map(|r| r.final_ix).map(|oi| acct(&oi).tensions as u64).collect()),
                "reach": distribution(rows.iter().filter_map(|r| r.final_ix).map(|oi| acct(&oi).reach as u64).collect()),
                "touched_documents_stored": distribution(rows.iter().filter_map(|r| r.final_ix).map(|oi| acct(&oi).pages as u64).collect()),
                "capped": rows.iter().filter_map(|r| r.final_ix).filter(|oi| acct(oi).capped).count(),
            },
            "document_size": {
                "status": status_counts,
                "touched_documents_measured": doc_stat(&|d| d.measured_docs as u64),
                "documents_missing_from_the_state": doc_stat(&|d| d.docs_missing),
                "total_document_blocks": doc_stat(&|d| d.total),
                "largest_document_blocks": doc_stat(&|d| d.largest),
                "scope_blocks_in_documents": doc_stat(&|d| d.scope_in_docs),
                "scope_blocks_outside_documents": doc_stat(&|d| d.scope_outside),
                "scope_blocks_not_in_the_state": doc_stat(&|d| d.scope_not_in_state),
                "documents_whose_size_differs_from_their_scope": doc_stat(&|d| d.differing),
                "unreadable_blocks": doc_stat(&|d| d.unreadable_blocks),
            },
            "final_payload_per_scope_block_fit": fit(&final_points).map(|(a, b)| json!({"intercept": a, "slope": b, "points": final_points.len()})),
            "lineage_payload_per_scope_block_fit": fit_of(&|i| rows[i].final_ix.map(|oi| acct(&oi).scope_blocks as f64)),
            "lineage_payload_per_document_block_fit": fit_of(&|i| measured(&docs[i]).then_some(docs[i].total as f64)),
        },
        "fields_over_occurrences": field_totals(&occurrences.iter().map(|o| &o.account).collect::<Vec<_>>()),
        "largest_landings": largest,
    });
    let text = serde_json::to_string_pretty(&census).unwrap();
    if let Some(out) = std::env::var_os("RDY_R6905_OUT") {
        let per_landing: Vec<Value> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                json!({
                    "landing": r.landing.to_string(),
                    "final_source": r.final_source,
                    "final_payload": r.final_ix.map(|oi| acct(&oi).payload),
                    "final_scope_blocks": r.final_ix.map(|oi| acct(&oi).scope_blocks),
                    "final_issues": r.final_ix.map(|oi| acct(&oi).issues),
                    "final_tensions": r.final_ix.map(|oi| acct(&oi).tensions),
                    "final_reach": r.final_ix.map(|oi| acct(&oi).reach),
                    "final_fields": r.final_ix.map(|oi| acct(&oi).fields.clone()),
                    "lineage_frames": r.all.len(),
                    "lineage_distinct": r.distinct.len(),
                    "versions_assessed": r.versions,
                    "lineage_payload": payload_of(&r.all),
                    "lineage_frame": frame_of(&r.all),
                    "lineage_fields": field_totals(&accounts_of(&r.all)),
                    "documents": docs[i].json(),
                })
            })
            .collect();
        let whole = json!({"census": census, "landings": per_landing});
        std::fs::write(out, serde_json::to_vec_pretty(&whole).unwrap()).unwrap();
    }
    println!("R6905_CENSUS {text}");
}
