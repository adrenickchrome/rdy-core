//! r6113 (D-XF2HP; D-ATBP6, D-W7KAK, D-KQ4CA): the chat path and the CLI propose the same
//! version. A decision it creates moves its pin to its target's final content in one change rdy
//! adds, and the cards, the bound plan, the assessment and the landing all read that final set:
//! the landed decision is not suspect and raises no re-affirmation card. A reaffirm item the
//! plan lists is one the reaffirm op takes on the same state, before and after the first
//! propose; an accepted decision that is not suspect gets no such item.
use rdy_engine::engine::{Engine, Local};
use rdy_engine::pending::{CARD_MAX_TOKENS, ItemKind, Pending, PendingQuery};
use rdy_engine::plan::PlanQuery;
use rdy_engine::{DecisionInput, OpInput, ProposalInfo, Rdy, ReadState, Scope, Session};
use rdy_mcp::tools::*;
use rdy_model::{BlockId, Hash};
use rdy_qa::daemon::Served;
use rdy_qa::fixtures::{agent, approver, land, write, write_as, writer};
use rdy_qa::intake::{PERSON, TEST_SUMMARY, confirm_exceptions};
use serde_json::{Value, json};
use std::sync::Arc;

const REFRESH: &str = "refresh pins written by this proposal";
const ACTOR: &str = "agent:qa";
const RUN: &str = "r1";

fn id(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

fn p<T: serde::de::DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

fn me() -> Session {
    agent(ACTOR, Some(RUN))
}

/// Canon: doc `spec`, section `Rules` and claim t.
fn seed(r: &mut Rdy) -> (String, String) {
    let w = write(
        r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$t", "parent": "$s", "body": "T holds 30 days."}
        ]),
    )
    .unwrap();
    land(r, "seed").unwrap();
    (w.created["$s"].clone(), w.created["$t"].clone())
}

/// [`seed`], then, in view `v` as agent:qa: decision d that depends on t, and a later edit of
/// t. Returns (t, d).
fn scenario(r: &mut Rdy) -> (String, String) {
    let (s, t) = seed(r);
    let d = r
        .decide(
            &me(),
            "v",
            DecisionInput {
                parent: s,
                statement: "T stays short".into(),
                depends_on: vec![t.clone()],
                ..Default::default()
            },
        )
        .unwrap();
    let d = d.created["$decision"].clone();
    write_as(
        r,
        &me(),
        "v",
        json!([{"op": "update", "id": t, "body": "T holds 7 days."}]),
    )
    .unwrap();
    (t, d)
}

fn queue(st: &ReadState) -> Pending {
    st.pending(&PendingQuery {
        person: PERSON.into(),
        session_ref: None,
        max_tokens: CARD_MAX_TOKENS,
    })
    .expect("pending")
}

fn content(st: &ReadState, scope: &Scope, b: &str) -> Hash {
    st.block(scope, &id(b))
        .unwrap()
        .content_hash_with(st.reader().tracking())
}

/// What the version `pref` (`vid`) binds, with t and d named `t` and `d`: its changes, the pin
/// its refresh moves, the approve card's facts, the confirm card's ref, the bound plan's items
/// and whether it is ready with an assessment. The decision is named at its final version.
fn bound(st: &ReadState, vid: &str, pref: &str, t: &str, d: &str) -> Value {
    let v = Scope::View("v".into());
    let stored = st.reader().proposal(&vid.parse().unwrap()).unwrap();
    let changes: Vec<rdy_model::Change> = stored
        .changes
        .iter()
        .map(|c| st.reader().change(c).unwrap())
        .collect();
    let last = changes.last().unwrap();
    let final_t = content(st, &v, t);
    let refreshed: Vec<Value> = last
        .ops
        .iter()
        .map(|op| match op {
            rdy_model::Op::Update { block, .. } => json!({
                "block": if block.id.as_str() == d { "d" } else { "?" },
                "pins": block.pins.iter().map(|(k, h)| json!([
                    if k.as_str() == t { "t" } else { "?" },
                    if *h == final_t { "final" } else { "stale" }
                ])).collect::<Vec<_>>(),
            }),
            other => json!(format!("{other:?}")),
        })
        .collect();
    let d_version = st.block(&v, &id(d)).unwrap().version_hash().short();
    let name = |s: &str| {
        s.replace(&format!("{d}@{d_version}"), "d@final")
            .replace(d, "d")
            .replace(t, "t")
    };
    let q = queue(st);
    let approve = q
        .items
        .iter()
        .find(|i| i.kind == ItemKind::Approve && i.r#ref == pref)
        .expect("the approve card");
    let facts: Vec<Value> = approve
        .facts
        .iter()
        .filter(|f| {
            [
                "Changes",
                "Decisions",
                "Re-affirms",
                "Change plan",
                "Exceptions",
            ]
            .contains(&f.name.as_ref())
        })
        .map(|f| json!([f.name, name(&f.value)]))
        .collect();
    let confirms: Vec<String> = q
        .items
        .iter()
        .filter(|i| i.kind == ItemKind::Confirm && i.batch.as_deref() == Some(pref))
        .map(|i| name(&i.r#ref))
        .collect();
    let plan = serde_json::to_value(
        st.change_plan(
            &PlanQuery {
                proposal: Some(pref.into()),
                max_tokens: Some(100_000),
                ..Default::default()
            },
            "work",
        )
        .unwrap(),
    )
    .unwrap();
    let items: Vec<Value> = plan["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            json!([
                i["kind"],
                name(i["subject"].as_str().unwrap()),
                name(i["cause"].as_str().unwrap()),
                i["state"]
            ])
        })
        .collect();
    json!({
        "changes": changes.len(),
        "last": last.message,
        "refreshed": refreshed,
        "facts": facts,
        "confirms": confirms,
        "plan": items,
        "reaffirm_cards": q.items.iter().filter(|i| i.kind == ItemKind::Reaffirm).count(),
    })
}

/// What landing `vid` leaves: d's pin of t is t's canon content, d has no suspect, and the
/// person's queue holds no re-affirmation card.
fn landed(r: &mut Rdy, vid: &str, pref: &str, t: &str, d: &str) {
    confirm_exceptions(r, &approver(), pref);
    r.land(&approver(), vid).unwrap();
    let st = r.read();
    let c = Scope::Canon;
    assert_eq!(
        st.block(&c, &id(d)).unwrap().pins.get(&id(t)).copied(),
        Some(content(&st, &c, t))
    );
    assert!(
        st.suspects(&c).unwrap().iter().all(|s| s.block != id(d)),
        "{:?}",
        st.suspects(&c).unwrap()
    );
    assert_eq!(
        queue(&st)
            .items
            .iter()
            .filter(|i| i.kind == ItemKind::Reaffirm)
            .count(),
        0
    );
}

fn want() -> Value {
    json!({
        "changes": 3,
        "last": REFRESH,
        "refreshed": [{"block": "d", "pins": [["t", "final"]]}],
        "facts": [
            ["Changes", "1 doc, 2 blocks"],
            ["Decisions", "1 new: d \"T stays short\""],
            ["Re-affirms", "none"],
            ["Change plan", "0 open, 1 closed, 0 deferred"],
            ["Exceptions", "1: d@final"]
        ],
        "confirms": ["d@final"],
        "plan": [["update", "d", "t", "closed"]],
        "reaffirm_cards": 0,
    })
}

#[test]
fn r6113_cards_and_landing_bind_final_pins() {
    // ---- the chat path: rdy_propose ----
    let (_dir, mut r) = rdy_qa::fixtures::project();
    let (t, d) = scenario(&mut r);
    let engine = Arc::new(Local::new(r));
    let mut st = McpState::new(engine.clone());
    rdy_session(
        &mut st,
        p(json!({"actor": ACTOR, "run": RUN, "role": "writer", "view": "v"})),
    )
    .unwrap();
    let prop = rdy_propose(&mut st, p(json!({"title": "v", "summary": TEST_SUMMARY}))).unwrap();
    assert_eq!(prop["changes"], 3, "{prop:#}");
    assert_eq!(prop["ready"], true, "{prop:#}");
    assert!(prop["assessment"].is_string(), "{prop:#}");
    let (vid, pref) = (
        prop["id"].as_str().unwrap().to_string(),
        prop["ref"].as_str().unwrap().to_string(),
    );
    let chat = bound(&engine.read(), &vid, &pref, &t, &d);
    assert_eq!(chat, want());
    // the chat reads of the version bind the same plan
    let plan = rdy_plan(&mut st, p(json!({"proposal": pref}))).unwrap();
    assert_eq!(plan["counts"]["open"], 0, "{plan:#}");
    drop(st);
    let (v2, p2, t2, d2) = (vid.clone(), pref.clone(), t.clone(), d.clone());
    engine
        .write(Box::new(move |r| {
            landed(r, &v2, &p2, &t2, &d2);
            Ok(Value::Null)
        }))
        .unwrap();
    drop(engine);

    // ---- the fallback path: `rdy propose` ----
    let s = Served::new();
    let mut r = Rdy::open(s.dir.path()).unwrap();
    let (t, d) = scenario(&mut r);
    r.close().unwrap();
    let (ok, v) = s.json_as(
        ACTOR,
        Some(RUN),
        &[
            "--json",
            "propose",
            "--title",
            "v",
            "--view",
            "v",
            "--summary",
            TEST_SUMMARY,
        ],
    );
    assert!(ok, "{v}");
    assert_eq!(v["changes"], 3, "{v:#}");
    assert_eq!(v["ready"], true, "{v:#}");
    assert!(v["assessment"].is_string(), "{v:#}");
    s.stop();
    let mut r = Rdy::open(s.dir.path()).unwrap();
    let (vid, pref) = (
        v["id"].as_str().unwrap().to_string(),
        v["ref"].as_str().unwrap().to_string(),
    );
    let cli = bound(&r.read(), &vid, &pref, &t, &d);
    assert_eq!(cli, chat, "the CLI binds what the chat path binds");
    landed(&mut r, &vid, &pref, &t, &d);
}

/// The open reaffirm items of `view`'s plan, as (subject, cause).
fn open_reaffirms(r: &Rdy, view: &str) -> Vec<(String, String)> {
    let plan = serde_json::to_value(
        r.read()
            .change_plan(
                &PlanQuery {
                    view: Some(view.into()),
                    max_tokens: Some(100_000),
                    ..Default::default()
                },
                "work",
            )
            .unwrap(),
    )
    .unwrap();
    let mut out: Vec<(String, String)> = plan["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == "reaffirm" && i["state"] == "open")
        .map(|i| {
            (
                i["subject"].as_str().unwrap().to_string(),
                i["cause"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    out.sort();
    out
}

fn reaffirm_op(subject: &str, cause: &str) -> OpInput {
    OpInput::Reaffirm {
        id: Some(subject.into()),
        because: None,
        base: None,
        targets: Some(vec![cause.into()]),
        reason: "Still holds.".into(),
    }
}

/// Each listed item, on the state that lists it, is one the reaffirm op selects.
fn consumable(r: &Rdy, view: &str, items: &[(String, String)]) {
    for (subject, cause) in items {
        let selected = r
            .reaffirm_selection(&writer(), view, &[reaffirm_op(subject, cause)])
            .unwrap_or_else(|e| panic!("reaffirm {subject} on {cause}: {e}"));
        assert!(selected.contains(&id(subject)), "{selected:?}");
    }
}

/// D-ATBP6, D-XF2HP: every reaffirm item the plan lists is taken by the reaffirm op on the same
/// state, before and after the first propose (the refresh of a re-affirmed cause included); an
/// accepted decision that is not suspect has no item, and the op refuses it.
#[test]
fn r6113_listed_reaffirm_items_are_consumable() {
    let (_dir, mut r) = rdy_qa::fixtures::project();
    let w = write(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$t", "parent": "$s", "body": "T holds 30 days."},
            {"op": "create", "type": "claim", "id": "$u", "parent": "$s", "body": "U holds."},
            {"op": "create", "type": "claim", "id": "$v", "parent": "$s", "body": "V holds."}
        ]),
    )
    .unwrap();
    land(&mut r, "seed").unwrap();
    let g = |k: &str| w.created[k].clone();
    let (s, t, u, v) = (g("$s"), g("$t"), g("$u"), g("$v"));
    let decide = |r: &mut Rdy, statement: &str, on: &[&str]| {
        r.decide(
            &writer(),
            "k",
            DecisionInput {
                parent: s.clone(),
                statement: statement.into(),
                depends_on: on.iter().map(|x| x.to_string()).collect(),
                ..Default::default()
            },
        )
        .unwrap()
        .created["$decision"]
            .clone()
    };
    let a = decide(&mut r, "A follows T and U", &[&t, &u]);
    let n = decide(&mut r, "N follows V", &[&v]);
    land(&mut r, "k").unwrap();
    for (x, body) in [(&t, "T holds 7 days."), (&u, "U holds twice.")] {
        write(
            &mut r,
            "w",
            json!([{"op": "update", "id": x, "body": body}]),
        )
        .unwrap();
    }
    let mut want = vec![(a.clone(), t.clone()), (a.clone(), u.clone())];
    want.sort();
    assert_eq!(open_reaffirms(&r, "w"), want);
    consumable(&r, "w", &want);
    // n is not suspect: no item, and the op refuses it
    assert!(
        r.reaffirm_selection(&writer(), "w", &[reaffirm_op(&n, &v)])
            .is_err()
    );

    // a re-affirmed on t, then t edited again: after the first propose the refresh moved the
    // re-affirmed pin, and the item left on u is still one the op takes
    write(
        &mut r,
        "w",
        json!([{"op": "reaffirm", "id": a, "targets": [t], "reason": "Still holds."}]),
    )
    .unwrap();
    write(
        &mut r,
        "w",
        json!([{"op": "update", "id": t, "body": "T holds 3 days."}]),
    )
    .unwrap();
    let p: ProposalInfo = r.propose(&writer(), "w", "w", Some(TEST_SUMMARY)).unwrap();
    assert_eq!(
        r.store()
            .proposal(&p.id.parse().unwrap())
            .unwrap()
            .changes
            .iter()
            .filter(|c| r.read().reader().change(c).unwrap().message == REFRESH)
            .count(),
        1
    );
    let after = vec![(a.clone(), u.clone())];
    assert_eq!(open_reaffirms(&r, "w"), after);
    consumable(&r, "w", &after);
    assert!(
        r.reaffirm_selection(&writer(), "w", &[reaffirm_op(&a, &t)])
            .is_err()
    );
    // the op closes the listed item
    write(
        &mut r,
        "w",
        json!([{"op": "reaffirm", "id": a, "targets": [u], "reason": "Still holds."}]),
    )
    .unwrap();
    assert_eq!(open_reaffirms(&r, "w"), vec![]);
}
