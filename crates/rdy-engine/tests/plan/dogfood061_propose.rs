//! r6113 (D-XF2HP; D-W7KAK, D-ATBP6, D-YFDG3): at propose, rdy moves each pin of a decision
//! that the version itself wrote (a decision it creates, a re-affirmation it writes) to its
//! target's final content, when the version also writes that target: one change, before the
//! assessment, that the version lists. A pin inherited from canon, a pin of an accepted decision
//! the version does not re-affirm, a foreign pin, a pin to a deleted target and a pin to a target
//! only a change left out of the version writes all stay as they are. A refusal before the
//! writes writes nothing.
use crate::common;

use rdy_engine::plan::{PlanAnswerInput, PlanQuery, ProposePlanRequest};
use rdy_engine::{
    DecisionInput, E_DEPS_MISSING, E_LIMIT, E_PERMISSION, E_PLAN_ITEM, ProposalInfo, Rdy, RdyError,
    Scope, Session, WriteRequest, WriteResult, parse_ops,
};
use rdy_model::foreign::{
    ForeignDerived, ForeignEntry, ForeignEvent, ForeignId, ForeignPublication, ForeignSource,
    ForeignVersion, selection_identity,
};
use rdy_model::plan::{PlanAct, PlanKind, item_display, item_hash};
use rdy_model::{
    Block, BlockId, Change, EditorialClass, FieldValue, Hash, Justification, Op, Provenance,
    RepoId, Role,
};
use rdy_store::{codec, kinds};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The message of the change rdy adds.
const REFRESH: &str = "refresh pins written by this proposal";

// ---- sessions, writes and reads ----

fn writer() -> Session {
    Session::human("human:qa".into(), Role::Writer).unwrap()
}

fn approver() -> Session {
    Session::human("human:qa".into(), Role::Approver).unwrap()
}

fn id(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

fn view(v: &str) -> Scope {
    Scope::View(v.into())
}

fn project() -> (tempfile::TempDir, Rdy) {
    let dir = tempfile::tempdir().unwrap();
    let r = Rdy::init(&dir.path().join("p"), "rdy-standard").unwrap();
    (dir, r)
}

fn write_as(
    r: &mut Rdy,
    v: &str,
    ops: Value,
    justification: Option<Justification>,
) -> Result<WriteResult, RdyError> {
    r.write(
        &writer(),
        WriteRequest {
            view: v.into(),
            ops: parse_ops(ops.as_array().unwrap().clone()).unwrap(),
            justification,
            message: String::new(),
        },
    )
}

fn put(r: &mut Rdy, v: &str, ops: Value) -> WriteResult {
    write_as(r, v, ops, None).unwrap_or_else(|e| panic!("write to {v}: {e}"))
}

fn change_of(w: &WriteResult) -> Hash {
    w.change.parse().unwrap()
}

fn edit(r: &mut Rdy, v: &str, target: &BlockId, body: &str) -> Hash {
    change_of(&put(
        r,
        v,
        json!([{"op": "update", "id": target.to_string(), "body": body}]),
    ))
}

/// A decision under `parent` that depends on `depends_on`, written in `v`: its id and change.
fn decide(r: &mut Rdy, v: &str, s: &str, parent: &BlockId, depends_on: &[&BlockId]) -> BlockId {
    let w = r
        .decide(
            &writer(),
            v,
            DecisionInput {
                parent: parent.to_string(),
                statement: s.into(),
                depends_on: depends_on.iter().map(|t| t.to_string()).collect(),
                ..Default::default()
            },
        )
        .unwrap_or_else(|e| panic!("decide in {v}: {e}"));
    id(&w.created["$decision"])
}

fn reaffirm(r: &mut Rdy, v: &str, d: &BlockId, targets: &[&BlockId]) -> Hash {
    change_of(&put(
        r,
        v,
        json!([{"op": "reaffirm", "id": d.to_string(),
                "targets": targets.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
                "reason": "Still holds."}]),
    ))
}

fn try_propose(r: &mut Rdy, v: &str) -> Result<ProposalInfo, RdyError> {
    r.propose(&writer(), v, v, Some(common::TEST_SUMMARY))
}

fn propose(r: &mut Rdy, v: &str) -> ProposalInfo {
    try_propose(r, v).unwrap_or_else(|e| panic!("propose {v}: {e}"))
}

/// Proposes and lands `v`; returns the version that landed.
fn land(r: &mut Rdy, v: &str) -> ProposalInfo {
    let p = propose(r, v);
    land_version(r, &p);
    p
}

fn land_version(r: &mut Rdy, p: &ProposalInfo) {
    common::confirm_exceptions(r, &approver(), p);
    r.land(&approver(), &p.id)
        .unwrap_or_else(|e| panic!("land {}: {e}", p.r#ref));
}

fn block(r: &Rdy, scope: &Scope, b: &BlockId) -> Block {
    r.read().block(scope, b).unwrap()
}

/// The content identity of `b` in `scope`, as a pin records it.
fn content(r: &Rdy, scope: &Scope, b: &BlockId) -> Hash {
    let t = r.store().tracking().clone();
    block(r, scope, b).content_hash_with(&t)
}

fn pin(r: &Rdy, scope: &Scope, source: &BlockId, target: &BlockId) -> Option<Hash> {
    block(r, scope, source).pins.get(target).copied()
}

/// The stored changes of version `p`, in the version's order.
fn changes(r: &Rdy, p: &ProposalInfo) -> Vec<(Hash, Change)> {
    let h: Hash = p.id.parse().unwrap();
    let stored = r.store().proposal(&h).unwrap();
    stored
        .changes
        .iter()
        .map(|c| (*c, r.read().reader().change(c).unwrap()))
        .collect()
}

/// The refresh changes of version `p`.
fn refreshes(r: &Rdy, p: &ProposalInfo) -> Vec<(Hash, Change)> {
    changes(r, p)
        .into_iter()
        .filter(|(_, c)| c.message == REFRESH)
        .collect()
}

/// The (block, local pins) each op of `c` writes, in op order.
fn pinned(c: &Change) -> Vec<(String, Vec<(String, Hash)>)> {
    c.ops
        .iter()
        .map(|op| match op {
            Op::Update { block, .. } => (
                block.id.to_string(),
                block
                    .pins
                    .iter()
                    .map(|(t, h)| (t.to_string(), *h))
                    .collect(),
            ),
            other => panic!("a refresh writes updates only: {other:?}"),
        })
        .collect()
}

/// `b` with its local pins left out: what a refresh must keep byte for byte.
fn without_pins(b: &Block) -> Block {
    Block {
        pins: BTreeMap::new(),
        ..b.clone()
    }
}

fn suspects_of(r: &Rdy, scope: &Scope, source: &BlockId) -> Vec<String> {
    let mut out: Vec<String> = r
        .read()
        .suspects(scope)
        .unwrap()
        .into_iter()
        .filter(|s| s.block == *source)
        .map(|s| s.target.to_string())
        .collect();
    out.sort();
    out
}

fn whole(r: &Rdy, v: &str) -> Value {
    let p = r
        .read()
        .change_plan(
            &PlanQuery {
                view: Some(v.into()),
                max_tokens: Some(100_000),
                ..Default::default()
            },
            "work",
        )
        .unwrap();
    serde_json::to_value(p).unwrap()
}

fn pi(cause: &BlockId, subject: &BlockId, kind: PlanKind) -> String {
    item_display(&item_hash(cause, &subject.to_string(), kind))
}

/// The state of item `item` in plan `v`, `None` when the plan has no such item.
fn state(v: &Value, item: &str) -> Option<String> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == item)
        .map(|i| i["state"].as_str().unwrap().to_string())
}

/// Every ref and the log end: what a refused propose must leave as it was.
fn log_state(r: &Rdy) -> (rdy_engine::Location, Vec<(String, Vec<u8>)>) {
    (
        r.store().log_end(),
        r.read().reader().refs_with_prefix("").unwrap(),
    )
}

/// Canon: doc `spec`, section `Rules`, claims t, u, v and x.
struct Fx {
    sec: BlockId,
    t: BlockId,
    u: BlockId,
    v: BlockId,
    x: BlockId,
}

fn fixture(r: &mut Rdy) -> Fx {
    let w = put(
        r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$t", "parent": "$s", "body": "T holds 30 days."},
            {"op": "create", "type": "claim", "id": "$u", "parent": "$s", "body": "U holds."},
            {"op": "create", "type": "claim", "id": "$v", "parent": "$s", "body": "V holds."},
            {"op": "create", "type": "claim", "id": "$x", "parent": "$s", "body": "X holds."}
        ]),
    );
    land(r, "seed");
    let g = |k: &str| id(&w.created[k]);
    Fx {
        sec: g("$s"),
        t: g("$t"),
        u: g("$u"),
        v: g("$v"),
        x: g("$x"),
    }
}

/// A typed store commit of `b` in `v`, rewritten by `edit` (the raw-commit fixture): it keeps
/// every pin the block holds, where a write would drop a pin it no longer cites.
fn raw_update(r: &mut Rdy, v: &str, b: &BlockId, edit: impl FnOnce(&mut Block)) -> Hash {
    let mut next = block(r, &view(v), b);
    let base = next.version_hash();
    edit(&mut next);
    let deps = r.read().included(v).to_vec();
    let h = r
        .store_mut()
        .commit_to_view(
            v,
            Change {
                view: v.into(),
                ops: vec![Op::Update { base, block: next }],
                deps,
                provenance: Provenance {
                    actor: "human:qa".into(),
                    run: None,
                    role: Role::Writer,
                    at_ms: 5,
                },
                justification: None,
                message: String::new(),
                links: Default::default(),
                read_identity: None,
            },
        )
        .unwrap();
    r.invalidate();
    h
}

// ---- repo links: one cited repo, one delivery (as the rpl12 fixture builds it) ----

fn cited() -> RepoId {
    RepoId([7; 16])
}

fn foreign_block(id_: &str, body: &str) -> Block {
    Block {
        id: id(id_),
        block_type: "decision".into(),
        parent: None,
        order: "V".into(),
        fields: BTreeMap::from([("title".to_string(), FieldValue::Str("F".into()))]),
        body: body.into(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

fn foreign_version(b: &Block) -> ForeignVersion {
    ForeignVersion {
        id: b.id.clone(),
        version: Hash::of(&codec::item_new(kinds::BLOCK, b).1),
        content: Hash::of(format!("content of {} {}", b.id, b.body).as_bytes()),
        encoding: 0,
        derived: ForeignDerived::default(),
    }
}

/// Links repo `cited()` as alias `core` under a profile and delivers `b` once.
fn link_and_deliver(r: &mut Rdy, doc: &BlockId, b: &Block) {
    let w = put(
        r,
        "links",
        json!([{"op": "create", "type": "repo_link", "id": "$a", "parent": doc.to_string(),
                "fields": {"alias": "core", "repo": cited().to_string(), "profile": "pf-AGNT1"}}]),
    );
    land(r, "links");
    let v = foreign_version(b);
    let sel = BTreeMap::from([(b.id.clone(), v.version)]);
    let entry = ForeignEntry {
        repo: cited(),
        source: ForeignSource::Link {
            link: w.created["$a"].clone(),
            site: "hub.example".into(),
            at_ms: 1_760_000_000_000,
        },
        event: ForeignEvent::Delivery {
            prev: None,
            publication: ForeignPublication {
                tag: "v1".into(),
                profile: "pf-AGNT1".into(),
                profile_version: None,
            },
            set: None,
            added: vec![v],
            changed: vec![],
            removed: vec![],
            shells: vec![],
            selection: selection_identity(sel.iter()).unwrap(),
        },
    };
    r.store_mut()
        .put_foreign(&entry, std::slice::from_ref(b))
        .unwrap();
    r.publish_after_foreign_for_tests().unwrap();
}

// ---- tests ----

/// D-XF2HP: a decision the version creates pins its target at the content the decision saw.
/// The version's later edit of the target leaves that pin stale in the view; propose adds one
/// change that moves it to the target's final content, before the assessment, and lists it
/// last. The landing leaves the decision current on its target.
#[test]
fn r6113_created_decision_pins_its_targets_final_content() {
    let (_dir, mut r) = project();
    let fx = fixture(&mut r);
    let w = view("w");
    let first = content(&r, &w, &fx.t);
    let d = decide(&mut r, "w", "T stays short", &fx.sec, &[&fx.t]);
    let c1 = r.read().included("w").to_vec();
    assert_eq!(pin(&r, &w, &d, &fx.t), Some(first));
    let c2 = edit(&mut r, "w", &fx.t, "T holds 7 days.");
    let last = content(&r, &w, &fx.t);
    assert_ne!(first, last);
    assert_eq!(suspects_of(&r, &w, &d), vec![fx.t.to_string()]);
    let written = block(&r, &w, &d);

    let p = propose(&mut r, "w");
    let all = changes(&r, &p);
    assert_eq!(p.changes, 3, "{p:?}");
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].0, c1[0]);
    assert_eq!(all[1].0, c2);
    let (rh, rc) = &all[2];
    assert_eq!(rc.message, REFRESH);
    assert_eq!(
        pinned(rc),
        vec![(d.to_string(), vec![(fx.t.to_string(), last)])]
    );
    // the change builds on the change that wrote the decision, as the proposer; it carries
    // nothing but the pin
    assert_eq!(rc.deps, vec![c1[0]]);
    assert_eq!(rc.provenance.actor, "human:qa");
    assert_eq!(rc.justification, None);
    assert_eq!(r.read().included("w").last(), Some(rh));
    let now = block(&r, &w, &d);
    assert_eq!(without_pins(&now), without_pins(&written));
    assert_eq!(now.pins, BTreeMap::from([(fx.t.clone(), last)]));
    assert!(suspects_of(&r, &w, &d).is_empty());
    // the assessment is of the version with the refresh, written in the version's batch
    assert!(p.ready, "{:#?}", p.issues);
    assert!(p.assessment.is_some());

    land_version(&mut r, &p);
    assert_eq!(pin(&r, &Scope::Canon, &d, &fx.t), Some(last));
    assert!(suspects_of(&r, &Scope::Canon, &d).is_empty());

    // with rdy's key change (K1) too: the refresh follows it, and pins the key it gives
    let (_d2, mut r) = project();
    let fx = fixture(&mut r);
    r.new_doc(
        &writer(),
        "c",
        "engineering-handbook/onboarding/overview",
        None,
        Some("O"),
    )
    .unwrap();
    let w = r
        .new_doc(
            &writer(),
            "b",
            "product-handbook/onboarding/overview",
            None,
            Some("O"),
        )
        .unwrap();
    let doc = id(&w.created["$doc"]);
    land(&mut r, "c");
    let made = put(
        &mut r,
        "b",
        json!([{"op": "create", "type": "decision", "id": "$k", "parent": fx.sec.to_string(),
                "fields": {"statement": format!("O follows {{{{{doc}}}}}"), "status": "proposed"}}]),
    );
    let k = id(&made.created["$k"]);
    let b = view("b");
    let held = pin(&r, &b, &k, &doc);
    assert_eq!(held, Some(content(&r, &b, &doc)));
    let p = propose(&mut r, "b");
    assert!(p.keys.contains_key(doc.as_str()), "{:?}", p.keys);
    let all = changes(&r, &p);
    let n = all.len();
    assert!(
        all[n - 2].1.message.starts_with("new keys rdy derived"),
        "{all:?}"
    );
    assert_eq!(all[n - 1].1.message, REFRESH);
    let keyed = content(&r, &b, &doc);
    assert_ne!(Some(keyed), held, "the key is content");
    assert_eq!(
        pinned(&all[n - 1].1),
        vec![(k.to_string(), vec![(doc.to_string(), keyed)])]
    );
    assert_eq!(pin(&r, &b, &k, &doc), Some(keyed));
    assert!(p.ready, "{:#?}", p.issues);
}

/// D-XF2HP, D-W7KAK: a re-affirmation the version writes pins each cause it re-affirms; the
/// version's later edits of those causes move only those pins. A cause the version changed
/// but did not re-affirm keeps the pin canon gave it, stale, and its reaffirm item stays open;
/// an unchanged cause keeps its current pin. The re-affirmation record stays as written.
#[test]
fn r6113_reaffirmed_decision_refreshes_only_written_causes() {
    let (_dir, mut r) = project();
    let fx = fixture(&mut r);
    let a = decide(
        &mut r,
        "k",
        "A follows T, U, V and X",
        &fx.sec,
        &[&fx.t, &fx.u, &fx.v, &fx.x],
    );
    land(&mut r, "k");
    let canon_u = content(&r, &Scope::Canon, &fx.u);
    let canon_v = content(&r, &Scope::Canon, &fx.v);
    let w = view("w");
    edit(&mut r, "w", &fx.t, "T holds 7 days.");
    edit(&mut r, "w", &fx.u, "U holds twice.");
    edit(&mut r, "w", &fx.x, "X holds twice.");
    let plan = whole(&r, "w");
    for c in [&fx.t, &fx.u, &fx.x] {
        assert_eq!(
            state(&plan, &pi(c, &a, PlanKind::Reaffirm)).as_deref(),
            Some("open"),
            "{plan:#}"
        );
    }
    reaffirm(&mut r, "w", &a, &[&fx.t, &fx.x]);
    let reaffirmed = block(&r, &w, &a);
    // later edits of both re-affirmed causes: their pins are stale again
    edit(&mut r, "w", &fx.t, "T holds 3 days.");
    edit(&mut r, "w", &fx.x, "X holds three times.");
    let (final_t, final_x) = (content(&r, &w, &fx.t), content(&r, &w, &fx.x));
    assert_eq!(
        suspects_of(&r, &w, &a),
        vec![fx.t.to_string(), fx.u.to_string(), fx.x.to_string()]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    );

    let p = propose(&mut r, "w");
    let rs = refreshes(&r, &p);
    assert_eq!(rs.len(), 1, "{p:?}");
    let mut want = vec![
        (fx.t.to_string(), final_t),
        (fx.u.to_string(), canon_u),
        (fx.v.to_string(), canon_v),
        (fx.x.to_string(), final_x),
    ];
    want.sort();
    assert_eq!(pinned(&rs[0].1), vec![(a.to_string(), want)]);
    let now = block(&r, &w, &a);
    // only the two pins moved: every field, the re-affirmation record included, stays
    assert_eq!(without_pins(&now), without_pins(&reaffirmed));
    assert_eq!(now.pins[&fx.u], canon_u, "the inherited pin stays stale");
    assert_eq!(suspects_of(&r, &w, &a), vec![fx.u.to_string()]);
    let plan = whole(&r, "w");
    assert_eq!(
        state(&plan, &pi(&fx.u, &a, PlanKind::Reaffirm)).as_deref(),
        Some("open"),
        "{plan:#}"
    );
    for c in [&fx.t, &fx.x] {
        assert_ne!(
            state(&plan, &pi(c, &a, PlanKind::Reaffirm)).as_deref(),
            Some("open"),
            "{plan:#}"
        );
    }
    // the open item still takes the reaffirm op on the same state, and that closes it
    reaffirm(&mut r, "w", &a, &[&fx.u]);
    let plan = whole(&r, "w");
    assert_ne!(
        state(&plan, &pi(&fx.u, &a, PlanKind::Reaffirm)).as_deref(),
        Some("open"),
        "{plan:#}"
    );
}

/// D-W7KAK: no pin moves that the version did not write or whose target it does not write: a
/// tracking-only edit of an accepted decision keeps its stale pin; a foreign pin stays as the
/// citation holds it; a pin to a target the version deletes stays; and a subset that leaves
/// out the change of a target adds no refresh. Only the changes proposed decide.
#[test]
fn r6113_accepted_and_outside_subset_pins_do_not_move() {
    let (dir, mut r) = project();
    let fx = fixture(&mut r);
    let b = decide(&mut r, "k", "B follows T", &fx.sec, &[&fx.t]);
    land(&mut r, "k");
    let doc = block(&r, &Scope::Canon, &fx.sec).parent.unwrap();
    let f = foreign_block("d-FRGNX", "Use X.");
    link_and_deliver(&mut r, &doc, &f);
    let w = view("w");
    let canon_t = content(&r, &Scope::Canon, &fx.t);

    // a tracking-only edit of the accepted decision b, then the edit of its target t
    write_as(
        &mut r,
        "w",
        json!([{"op": "update", "id": b.to_string(), "fields": {"built": "1.0.0"}}]),
        Some(Justification::Editorial {
            class: EditorialClass::Clarify,
            reason: "the record follows the release".into(),
        }),
    )
    .unwrap();
    // a decision that cites a foreign block and v, and one that cites x, which the version
    // deletes
    let w1 = put(
        &mut r,
        "w",
        json!([
            {"op": "create", "type": "decision", "id": "$f", "parent": fx.sec.to_string(),
             "fields": {"statement": "F follows {{core:d-FRGNX}} and {{".to_string() + fx.v.as_str() + "}}", "status": "proposed"}},
            {"op": "create", "type": "decision", "id": "$g", "parent": fx.sec.to_string(),
             "fields": {"statement": "G follows {{".to_string() + fx.x.as_str() + "}}", "status": "proposed"}}
        ]),
    );
    let (fd, gd) = (id(&w1.created["$f"]), id(&w1.created["$g"]));
    let f_written = block(&r, &w, &fd);
    assert_eq!(f_written.foreign.pins.len(), 1, "{f_written:?}");
    edit(&mut r, "w", &fx.t, "T holds 7 days.");
    edit(&mut r, "w", &fx.v, "V holds twice.");
    // g stops citing x but keeps the pin (a typed store commit), and x is deleted
    raw_update(&mut r, "w", &gd, |b| {
        b.fields.insert(
            "statement".into(),
            FieldValue::Str("G follows the old rule".into()),
        );
    });
    put(
        &mut r,
        "w",
        json!([{"op": "delete", "id": fx.x.to_string()}]),
    );
    let g_written = block(&r, &w, &gd);
    assert!(g_written.pins.contains_key(&fx.x), "{g_written:?}");

    let p = propose(&mut r, "w");
    let rs = refreshes(&r, &p);
    assert_eq!(rs.len(), 1, "{p:?}");
    // f alone moves, and only its local pin of v: b and g are not touched
    assert_eq!(
        pinned(&rs[0].1),
        vec![(
            fd.to_string(),
            vec![(fx.v.to_string(), content(&r, &w, &fx.v))]
        )]
    );
    let f_now = block(&r, &w, &fd);
    assert_eq!(
        f_now.foreign, f_written.foreign,
        "foreign pins stay byte for byte"
    );
    assert_eq!(without_pins(&f_now), without_pins(&f_written));
    assert_eq!(
        block(&r, &w, &gd),
        g_written,
        "a deleted target keeps its pin"
    );
    assert_eq!(
        pin(&r, &w, &b, &fx.t),
        Some(canon_t),
        "tracking-only: stale"
    );
    assert_eq!(suspects_of(&r, &w, &b), vec![fx.t.to_string()]);
    let _ = ForeignId::new(cited(), id("d-FRGNX"));

    // a subset that leaves out the target's change: the pin is the version's, but its target
    // has no write in it
    let (_d2, mut r2) = {
        let d2 = tempfile::tempdir_in(dir.path()).unwrap();
        let r2 = Rdy::init(&d2.path().join("p"), "rdy-standard").unwrap();
        (d2, r2)
    };
    let fx2 = fixture(&mut r2);
    let d = decide(&mut r2, "s", "D follows U", &fx2.sec, &[&fx2.u]);
    let c1 = r2.read().included("s").to_vec();
    let before = pin(&r2, &view("s"), &d, &fx2.u);
    edit(&mut r2, "s", &fx2.u, "U holds twice.");
    let shown: Vec<String> = c1.iter().map(|h| h.to_string()).collect();
    let p = r2
        .propose_subset(
            &writer(),
            "s",
            "s",
            Some(&shown),
            Some(common::TEST_SUMMARY),
        )
        .unwrap();
    assert_eq!(p.changes, 1, "{p:?}");
    assert!(refreshes(&r2, &p).is_empty());
    assert_eq!(pin(&r2, &view("s"), &d, &fx2.u), before);
}

/// D-ME2HD order: an invalid plan answer, a subset that misses a dependency and a session that
/// may not propose are refused before rdy writes anything: the log, every ref and the blocks
/// stay as they were, and no refresh is written.
#[test]
fn r6113_failed_preflight_writes_no_refresh() {
    let (_dir, mut r) = project();
    let fx = fixture(&mut r);
    let w = view("w");
    let d = decide(&mut r, "w", "T stays short", &fx.sec, &[&fx.t]);
    let c_d = r.read().included("w").to_vec()[0];
    edit(&mut r, "w", &fx.t, "T holds 7 days.");
    let y = put(
        &mut r,
        "w",
        json!([{"op": "create", "type": "claim", "id": "$y", "parent": fx.sec.to_string(), "body": "Y holds."}]),
    );
    let y = id(&y.created["$y"]);
    let c_y2 = edit(&mut r, "w", &y, "Y holds twice.");
    let stale = block(&r, &w, &d);
    let before = log_state(&r);
    let check = |r: &Rdy| {
        assert_eq!(log_state(r), before);
        assert_eq!(block(r, &w, &d), stale);
        assert_eq!(r.read().included("w").len(), 4);
    };

    // an answer to an item the plan does not have
    let e = r
        .propose_plan(
            &writer(),
            ProposePlanRequest {
                summary: Some(common::TEST_SUMMARY),
                plan_answers: &[PlanAnswerInput {
                    item: "pi-0000000000000000".into(),
                    act: PlanAct::Defer,
                    reason: Some("later".into()),
                }],
                ..ProposePlanRequest::new("w", "w")
            },
        )
        .unwrap_err();
    assert_eq!(e.code, E_PLAN_ITEM, "{e}");
    check(&r);

    // a subset with the edit of y but not the change that creates y
    let subset = vec![c_d.to_string(), c_y2.to_string()];
    let e = r
        .propose_subset(
            &writer(),
            "w",
            "w",
            Some(&subset),
            Some(common::TEST_SUMMARY),
        )
        .unwrap_err();
    assert_eq!(e.code, E_DEPS_MISSING, "{e}");
    check(&r);

    // a reader may not propose
    let reader = Session::human("human:qa".into(), Role::Reader).unwrap();
    let e = r
        .propose(&reader, "w", "w", Some(common::TEST_SUMMARY))
        .unwrap_err();
    assert_eq!(e.code, E_PERMISSION, "{e}");
    check(&r);

    // the same view proposes, with the refresh
    let p = propose(&mut r, "w");
    assert_eq!(refreshes(&r, &p).len(), 1);
    assert_eq!(p.changes, 5);
}

/// One change for every decision the version wrote, one update per decision in id order, each
/// with only its moved pins; proposing again on that state adds none, and a later edit adds
/// one more. The refresh is bounded and refused whole: more than 5000 decisions, or a change
/// past one record, is `E_LIMIT` and writes nothing.
#[test]
fn r6113_refresh_is_one_change_and_idempotent() {
    let (dir, mut r) = project();
    let fx = fixture(&mut r);
    let w = view("w");
    let mut ds = vec![];
    for (s, cites) in [
        ("D1 follows T and U", vec![&fx.t, &fx.u]),
        ("D2 follows U", vec![&fx.u]),
        ("D3 follows T", vec![&fx.t]),
        ("D4 follows V", vec![&fx.v]),
    ] {
        ds.push(decide(&mut r, "w", s, &fx.sec, &cites));
    }
    edit(&mut r, "w", &fx.t, "T holds 7 days.");
    edit(&mut r, "w", &fx.u, "U holds twice.");
    let (ct, cu, cv) = (
        content(&r, &w, &fx.t),
        content(&r, &w, &fx.u),
        content(&r, &w, &fx.v),
    );
    let p1 = propose(&mut r, "w");
    let rs = refreshes(&r, &p1);
    assert_eq!(rs.len(), 1, "{p1:?}");
    let mut want = vec![
        (ds[0].to_string(), {
            let mut v = vec![(fx.t.to_string(), ct), (fx.u.to_string(), cu)];
            v.sort();
            v
        }),
        (ds[1].to_string(), vec![(fx.u.to_string(), cu)]),
        (ds[2].to_string(), vec![(fx.t.to_string(), ct)]),
    ];
    want.sort();
    // d4's target is unchanged: no op for it
    assert_eq!(pinned(&rs[0].1), want);
    assert_eq!(pin(&r, &w, &ds[3], &fx.v), Some(cv));
    let first = rs[0].0;

    // proposing again on that state: the next version lists the same refresh, and adds none
    let before = r.read().included("w").to_vec();
    let p2 = propose(&mut r, "w");
    assert_eq!(p2.version, 2);
    assert_eq!(r.read().included("w").to_vec(), before);
    let rs2 = refreshes(&r, &p2);
    assert_eq!(rs2.iter().map(|(h, _)| *h).collect::<Vec<_>>(), vec![first]);
    assert_eq!(p2.changes, p1.changes);

    // a later edit of t: one more refresh, of the decisions that cite t
    edit(&mut r, "w", &fx.t, "T holds 3 days.");
    let ct2 = content(&r, &w, &fx.t);
    let p3 = propose(&mut r, "w");
    let rs3 = refreshes(&r, &p3);
    assert_eq!(rs3.len(), 2, "{p3:?}");
    assert_eq!(rs3[0].0, first);
    let mut want = vec![
        (ds[0].to_string(), {
            let mut v = vec![(fx.t.to_string(), ct2), (fx.u.to_string(), cu)];
            v.sort();
            v
        }),
        (ds[2].to_string(), vec![(fx.t.to_string(), ct2)]),
    ];
    want.sort();
    assert_eq!(pinned(&rs3[1].1), want);

    // 5001 decisions created citing t, then t edited: more than 5000 blocks to refresh
    let (_d2, mut r2) = {
        let d2 = tempfile::tempdir_in(dir.path()).unwrap();
        let r2 = Rdy::init(&d2.path().join("p"), "rdy-standard").unwrap();
        (d2, r2)
    };
    let fx2 = fixture(&mut r2);
    let ops: Vec<Value> = (0..5001)
        .map(|i| {
            json!({"op": "create", "type": "decision", "parent": fx2.sec.to_string(),
                   "fields": {"statement": format!("D{i} follows {{{{{}}}}}", fx2.t), "status": "proposed"}})
        })
        .collect();
    put(&mut r2, "big", Value::Array(ops));
    edit(&mut r2, "big", &fx2.t, "T holds 7 days.");
    let before = log_state(&r2);
    let e = try_propose(&mut r2, "big").unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_LIMIT,
            "proposal pin refresh exceeds 5000 blocks, 100000 pins or 16777216 bytes",
            "repin the written blocks in smaller changes, then propose again"
        )
    );
    assert_eq!(log_state(&r2), before);

    // two decisions of 9 MB each: the one change would pass one record
    let (_d3, mut r3) = {
        let d3 = tempfile::tempdir_in(dir.path()).unwrap();
        let r3 = Rdy::init(&d3.path().join("p"), "rdy-standard").unwrap();
        (d3, r3)
    };
    let fx3 = fixture(&mut r3);
    let text = "Long words here. ".repeat(9 * 1024 * 1024 / 17);
    for i in 0..2 {
        put(
            &mut r3,
            "huge",
            json!([{"op": "create", "type": "decision", "parent": fx3.sec.to_string(),
                    "fields": {"statement": format!("H{i} follows {{{{{}}}}}", fx3.t), "status": "proposed"},
                    "body": text}]),
        );
    }
    edit(&mut r3, "huge", &fx3.t, "T holds 7 days.");
    let before = log_state(&r3);
    let e = try_propose(&mut r3, "huge").unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str()),
        (
            E_LIMIT,
            "proposal pin refresh exceeds 5000 blocks, 100000 pins or 16777216 bytes"
        )
    );
    assert_eq!(log_state(&r3), before);
}

// ---- fix round 1: tensions across the refresh ----

/// Canon holds a deprecated doc with claim `x` (the old rule).
fn deprecated_claim(r: &mut Rdy) -> BlockId {
    let w = put(
        r,
        "old",
        json!([
            {"op": "create", "type": "doc", "id": "$od", "fields": {"name": "old", "title": "Old", "doc_type": "overview", "lifecycle": "deprecated"}},
            {"op": "create", "type": "section", "id": "$o", "parent": "$od", "fields": {"title": "Old rules"}},
            {"op": "create", "type": "claim", "id": "$x", "parent": "$o", "body": "X is the old rule."}
        ]),
    );
    land(r, "old");
    id(&w.created["$x"])
}

/// The deprecated-reference tensions on `d` that the landing of `v` has.
fn deprecated_on(
    r: &Rdy,
    v: &str,
    d: &BlockId,
) -> Vec<std::sync::Arc<rdy_engine::tensions::Tension>> {
    let st = r.read();
    let changes = st.included(v);
    st.landing_tensions(v, &changes)
        .unwrap()
        .into_iter()
        .filter(|t| {
            t.kind == rdy_engine::tensions::TensionKind::DeprecatedReference
                && t.blocks().contains(d)
        })
        .collect()
}

/// The tension rows of plan `v`, as (state, kind count).
fn tension_rows(v: &Value) -> Vec<Value> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == "tension")
        .cloned()
        .collect()
}

/// View `w`: decision `d` created on `t` and the deprecated `x`, then `t` edited, so propose
/// refreshes `d`'s pin of `t`. Returns `d` and the tension the plan lists before propose.
fn deprecated_decision(r: &mut Rdy) -> (BlockId, std::sync::Arc<rdy_engine::tensions::Tension>) {
    let fx = fixture(r);
    let x = deprecated_claim(r);
    let d = decide(r, "w", "T follows the old X", &fx.sec, &[&fx.t, &x]);
    edit(r, "w", &fx.t, "T holds 7 days.");
    let mut before = deprecated_on(r, "w", &d);
    assert_eq!(before.len(), 1, "{before:#?}");
    let plan = whole(r, "w");
    let rows = tension_rows(&plan);
    assert_eq!(rows.len(), 1, "{plan:#}");
    assert_eq!(
        rows[0]["id"],
        rdy_engine::tensions::tension_label(&before[0].id)
    );
    assert_eq!(rows[0]["state"], "open", "{plan:#}");
    (d, before.pop().unwrap())
}

/// Fix round 1: the refresh, a pin-only write of the decision, resolves no tension the
/// decision's own write raised. Unanswered, the deprecated-reference tension stays an open
/// item after the refresh, so the version is not ready and does not land.
#[test]
fn r6113_refresh_keeps_an_unanswered_tension_open() {
    let (_dir, mut r) = project();
    let (d, _) = deprecated_decision(&mut r);

    let p = propose(&mut r, "w");
    assert_eq!(refreshes(&r, &p).len(), 1, "{p:?}");
    assert_eq!(deprecated_on(&r, "w", &d).len(), 1, "the tension stays");
    assert_eq!(
        serde_json::to_value(p.plan.by_kind["tension"]).unwrap(),
        json!({"open": 1, "closed": 0, "deferred": 0}),
        "{:#?}",
        p.plan
    );
    assert!(!p.ready, "{:#?}", p.issues);
    let plan = whole(&r, "w");
    let rows = tension_rows(&plan);
    assert_eq!(rows.len(), 1, "{plan:#}");
    assert_eq!(rows[0]["state"], "open", "{plan:#}");
    common::confirm_exceptions(&mut r, &approver(), &p);
    let e = r.land(&approver(), &p.id).unwrap_err();
    assert_eq!(e.code, rdy_engine::E_PROPOSAL_NOT_READY, "{e}");
}

/// Fix round 1: an answer to the tension the plan listed before propose holds after the
/// refresh: as a propose plan answer and as an answer the view recorded first. The version is
/// ready, its tension item closed, and the landing seals the confirm. Nothing is refused after
/// a write.
#[test]
fn r6113_refresh_carries_an_answer_to_a_listed_tension() {
    for recorded in [false, true] {
        let (_dir, mut r) = project();
        let (d, t) = deprecated_decision(&mut r);
        let answer = PlanAnswerInput {
            item: rdy_engine::tensions::tension_label(&t.id),
            act: PlanAct::Confirm,
            reason: Some("D keeps the old rule as history".into()),
        };
        let inputs = if recorded {
            r.answer_plan(&writer(), "w", std::slice::from_ref(&answer))
                .unwrap();
            vec![]
        } else {
            vec![answer]
        };
        let p = r
            .propose_plan(
                &writer(),
                ProposePlanRequest {
                    summary: Some(common::TEST_SUMMARY),
                    plan_answers: &inputs,
                    ..ProposePlanRequest::new("w", "w")
                },
            )
            .unwrap_or_else(|e| panic!("propose (recorded {recorded}): {e} {:?}", e.issues));
        assert_eq!(refreshes(&r, &p).len(), 1, "{p:?}");
        assert_eq!(p.changes, 3, "{p:?}");
        assert_eq!(deprecated_on(&r, "w", &d).len(), 1);
        assert_eq!(
            serde_json::to_value(p.plan.by_kind["tension"]).unwrap(),
            json!({"open": 0, "closed": 1, "deferred": 0}),
            "recorded {recorded}: {:#?}",
            p.plan
        );
        assert!(p.ready, "recorded {recorded}: {:#?}", p.issues);
        land_version(&mut r, &p);
        assert_eq!(pin(&r, &Scope::Canon, &d, &fixture_t(&r, &d)), {
            let t = fixture_t(&r, &d);
            Some(content(&r, &Scope::Canon, &t))
        });
    }
}

/// The local pin target of `d` that is not deprecated: the fixture's `t`.
fn fixture_t(r: &Rdy, d: &BlockId) -> BlockId {
    let b = block(r, &Scope::Canon, d);
    b.pins
        .keys()
        .find(|k| block(r, &Scope::Canon, k).body.starts_with("T holds"))
        .cloned()
        .unwrap()
}
