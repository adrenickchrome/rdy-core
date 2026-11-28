//! One neighbor confirm per subject (D-TQ304) and the reasoned confirm of a neighbor update
//! (D-XDWH6): a subject's neighbor confirm cells read as one logical item with every changed
//! cause, one answer covers all of them, and a new or changed cause lapses it. A reference-only
//! edit owes no section neighbor.
use crate::common;

use rdy_engine::plan::api::PlanAnswerSpec;
use rdy_engine::plan::group::PlanGroup;
use rdy_engine::plan::{
    PLAN_ITEM_FIX, PlanAnswerInput, PlanQuery, W_PLAN_ANSWER_LAPSED, neighbor_evidence,
    neighbor_item_id,
};
use rdy_engine::{
    E_BAD_INPUT, E_PLAN_ITEM, ProposalInfo, Rdy, RdyError, Scope, Session, WriteRequest,
    WriteResult, parse_ops,
};
use rdy_model::plan::{PlanAct, PlanKind, item_display, item_hash};
use rdy_model::{BlockId, Hash, Role};
use serde_json::{Value, json};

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

fn project() -> (tempfile::TempDir, Rdy) {
    let dir = tempfile::tempdir().unwrap();
    let r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    (dir, r)
}

fn try_put(r: &mut Rdy, view: &str, ops: Value) -> Result<WriteResult, RdyError> {
    r.write(
        &writer(),
        WriteRequest {
            view: view.into(),
            ops: parse_ops(ops.as_array().unwrap().clone()).unwrap(),
            justification: None,
            message: String::new(),
        },
    )
}

fn put(r: &mut Rdy, view: &str, ops: Value) -> WriteResult {
    try_put(r, view, ops).unwrap_or_else(|e| panic!("write to {view}: {e}"))
}

fn edit(r: &mut Rdy, view: &str, target: &str, body: &str) -> WriteResult {
    put(
        r,
        view,
        json!([{"op": "update", "id": target, "body": body}]),
    )
}

fn propose(r: &mut Rdy, view: &str) -> ProposalInfo {
    r.propose(&writer(), view, view, Some(common::TEST_SUMMARY))
        .unwrap()
}

/// Proposes and lands `view`; returns the landing.
fn land(r: &mut Rdy, view: &str) -> String {
    let p = propose(r, view);
    common::confirm_exceptions(r, &approver(), &p);
    r.land(&approver(), &p.id).unwrap()
}

/// Writes `ops` to `seed` and lands it; returns the created ids by placeholder.
fn seed(r: &mut Rdy, ops: Value) -> std::collections::BTreeMap<String, String> {
    let w = put(r, "seed", ops);
    land(r, "seed");
    w.created
}

fn plan_of(r: &Rdy, q: &PlanQuery) -> Result<Value, RdyError> {
    r.read()
        .change_plan(q, "work")
        .map(|p| serde_json::to_value(p).unwrap())
}

fn plan(r: &Rdy, q: &PlanQuery) -> Value {
    plan_of(r, q).unwrap_or_else(|e| panic!("plan {q:?}: {e}"))
}

/// The whole plan of `view`, uncut.
fn whole(r: &Rdy, view: &str) -> Value {
    let v = plan(
        r,
        &PlanQuery {
            view: Some(view.into()),
            max_tokens: Some(100_000),
            ..Default::default()
        },
    );
    assert!(v.get("next").is_none(), "{v}");
    v
}

fn items(v: &Value) -> &Vec<Value> {
    v["items"].as_array().unwrap()
}

fn row<'v>(v: &'v Value, item: &str) -> &'v Value {
    items(v)
        .iter()
        .find(|i| i["id"] == item)
        .unwrap_or_else(|| panic!("no item {item}: {v:#}"))
}

/// The display id of one computed cell.
fn pi(cause: &str, subject: &str, kind: PlanKind) -> String {
    item_display(&item_hash(&id(cause), subject, kind))
}

/// `causes` as full block ids in id order, deduplicated.
fn sorted(causes: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = causes.iter().map(|c| c.to_string()).collect();
    out.sort();
    out.dedup();
    out
}

/// The logical id of `subject`'s neighbor confirm with `causes`.
fn npi(subject: &str, causes: &[&str]) -> String {
    let ids: Vec<BlockId> = sorted(causes).iter().map(|c| id(c)).collect();
    let refs: Vec<&BlockId> = ids.iter().collect();
    item_display(&neighbor_item_id(subject, &refs))
}

/// The content identity of `block` in `view`, as the plan binds it.
fn content(r: &Rdy, view: &str, block: &str) -> Hash {
    let tracking = r.store().tracking().clone();
    let st = r.read();
    let m = st.materialized(&Scope::View(view.into())).unwrap();
    m.get(&id(block)).unwrap().content_hash_with(&tracking)
}

/// The aggregate cause evidence of `subject`'s neighbor confirm with `causes` in `view`.
fn evidence(r: &Rdy, view: &str, subject: &str, causes: &[&str]) -> Hash {
    let ids: Vec<BlockId> = sorted(causes).iter().map(|c| id(c)).collect();
    let pairs: Vec<(&BlockId, Hash)> = ids
        .iter()
        .map(|c| (c, content(r, view, c.as_str())))
        .collect();
    neighbor_evidence(subject, &pairs)
}

fn ans(item: &str, act: PlanAct, reason: Option<&str>) -> PlanAnswerInput {
    PlanAnswerInput {
        item: item.into(),
        act,
        reason: reason.map(str::to_string),
    }
}

fn answer(r: &mut Rdy, view: &str, answers: &[PlanAnswerInput]) -> Hash {
    r.answer_plan(&writer(), view, answers)
        .unwrap_or_else(|e| panic!("answer {view}: {e}"))
}

fn expect_err(e: RdyError, code: &str, message: &str, fix: &str) {
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (code, message, fix),
        "{e}"
    );
}

/// Every ref and the log end: what a refused answer must leave as it was.
fn log_state(r: &Rdy) -> (rdy_engine::Location, Vec<(String, Vec<u8>)>) {
    (
        r.store().log_end(),
        r.read().reader().refs_with_prefix("").unwrap(),
    )
}

fn lapse_notes(v: &Value) -> usize {
    v["notes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["code"] == W_PLAN_ANSWER_LAPSED)
        .count()
}

fn group_spec(g: PlanGroup, act: PlanAct, reason: Option<&str>, repin: bool) -> PlanAnswerSpec {
    PlanAnswerSpec {
        item: None,
        group: Some(g),
        act,
        reason: reason.map(str::to_string),
        repin,
        implements: None,
        editorial: None,
        reflects: None,
    }
}

fn item_spec(item: &str, act: PlanAct, reason: Option<&str>) -> PlanAnswerSpec {
    PlanAnswerSpec {
        item: Some(item.into()),
        group: None,
        act,
        reason: reason.map(str::to_string),
        repin: false,
        implements: None,
        editorial: None,
        reflects: None,
    }
}

fn neighbor_group() -> PlanGroup {
    PlanGroup {
        edge: Some("neighbor".into()),
        ..Default::default()
    }
}

/// Canon: doc `spec`, section `Rules` with claims a ("A holds."), c ("C stands."), s and t,
/// and `extra` more plain claims after them. An edit of a and c owes s, t and each extra claim
/// one neighbor confirm, with both causes.
struct Siblings {
    a: String,
    c: String,
    s: String,
    t: String,
    extra: Vec<String>,
}

fn siblings(r: &mut Rdy, extra: usize) -> Siblings {
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}}),
        json!({"op": "create", "type": "section", "id": "$s0", "parent": "$d", "fields": {"title": "Rules"}}),
        json!({"op": "create", "type": "claim", "id": "$a", "parent": "$s0", "body": "A holds."}),
        json!({"op": "create", "type": "claim", "id": "$c", "parent": "$s0", "body": "C stands."}),
        json!({"op": "create", "type": "claim", "id": "$s", "parent": "$s0", "body": "S waits."}),
        json!({"op": "create", "type": "claim", "id": "$t", "parent": "$s0", "body": "T waits."}),
    ];
    for i in 0..extra {
        ops.push(
            json!({"op": "create", "type": "claim", "id": format!("$x{i}"), "parent": "$s0",
            "body": format!("X{i} waits.")}),
        );
    }
    let ids = seed(r, Value::Array(ops));
    Siblings {
        a: ids["$a"].clone(),
        c: ids["$c"].clone(),
        s: ids["$s"].clone(),
        t: ids["$t"].clone(),
        extra: (0..extra).map(|i| ids[&format!("$x{i}")].clone()).collect(),
    }
}

/// Edits a and c of [`siblings`] in `view`, in one write.
fn edit_both(r: &mut Rdy, view: &str, w: &Siblings) -> WriteResult {
    put(
        r,
        view,
        json!([
            {"op": "update", "id": w.a, "body": "A holds firmly."},
            {"op": "update", "id": w.c, "body": "C stands firm."}
        ]),
    )
}

// ---- tests ----

/// D-TQ304: one neighbor confirm per subject with every changed cause in id order and `cause`
/// as the first; repeated reads are equal; one answer binds every cell to the same aggregate
/// evidence; a cell's own id is no alias of the logical item.
#[test]
fn r614_one_neighbor_confirm_has_all_causes() {
    let (dir, mut r) = project();
    let w = siblings(&mut r, 0);
    edit_both(&mut r, "w", &w);
    let v = whole(&r, "w");
    let causes = sorted(&[&w.a, &w.c]);
    let mut want: Vec<Value> = [&w.s, &w.t]
        .iter()
        .map(|sub| {
            json!({"id": npi(sub, &[&w.a, &w.c]), "kind": "confirm", "subject": sub,
                   "cause": causes[0], "causes": causes, "edge": "neighbor", "state": "open"})
        })
        .collect();
    want.sort_by(|x, y| x["id"].as_str().cmp(&y["id"].as_str()));
    assert_eq!(items(&v), &want, "{v:#}");
    assert_eq!(
        v["counts"]["by_kind"]["confirm"],
        json!({"open": 2, "closed": 0, "deferred": 0})
    );
    // stable repeated reads, also after a reopen
    assert_eq!(whole(&r, "w"), v);
    drop(r);
    let mut r = Rdy::open(dir.path()).unwrap();
    assert_eq!(whole(&r, "w"), v);

    // a cell's own id names no item of the plan
    let cell = pi(&w.a, &w.s, PlanKind::Confirm);
    let before = log_state(&r);
    expect_err(
        r.answer_plan(
            &writer(),
            "w",
            &[ans(&cell, PlanAct::Confirm, Some("holds"))],
        )
        .unwrap_err(),
        E_PLAN_ITEM,
        &format!("{cell} is not an item of the change plan for view:w"),
        &format!("{PLAN_ITEM_FIX} Open items: 2."),
    );
    assert_eq!(log_state(&r), before);

    // one answer: one stored answer per cell, each with the item's subject and aggregate
    // evidence, act, reason and author
    let item = npi(&w.s, &[&w.a, &w.c]);
    let h = answer(
        &mut r,
        "w",
        &[ans(&item, PlanAct::Confirm, Some("  S holds  "))],
    );
    let p = r.read().reader().plan(&h).unwrap();
    let mut cells: Vec<Hash> = [&w.a, &w.c]
        .iter()
        .map(|c| item_hash(&id(c), &w.s, PlanKind::Confirm))
        .collect();
    cells.sort();
    assert_eq!(p.answers.iter().map(|a| a.item).collect::<Vec<_>>(), cells);
    let ev = evidence(&r, "w", &w.s, &[&w.a, &w.c]);
    for a in &p.answers {
        assert_eq!(a.act, PlanAct::Confirm);
        assert_eq!(a.reason.as_deref(), Some("S holds"));
        assert_eq!(a.subject, Some(content(&r, "w", &w.s)));
        assert_eq!(a.cause, ev);
        assert_eq!(a.by, p.answers[0].by);
    }
    let v = whole(&r, "w");
    let s = row(&v, &item);
    assert_eq!(
        (&s["state"], &s["answer"]["act"], &s["answer"]["reason"]),
        (&json!("closed"), &json!("confirm"), &json!("S holds"))
    );
    assert_eq!(row(&v, &npi(&w.t, &[&w.a, &w.c]))["state"], "open");
    assert_eq!(lapse_notes(&v), 0);
}

/// A new cause makes a new logical item and lapses the old answer whole; a content change of a
/// cause lapses the answer of the same item; neither leaves part of it standing.
#[test]
fn r614_a_new_cause_lapses_the_whole_answer() {
    let (_d, mut r) = project();
    let w = siblings(&mut r, 0);
    edit(&mut r, "w", &w.a, "A holds firmly.");
    let one = npi(&w.s, &[&w.a]);
    answer(&mut r, "w", &[ans(&one, PlanAct::Confirm, Some("S holds"))]);
    assert_eq!(row(&whole(&r, "w"), &one)["state"], "closed");

    // c changes too: s owes one item for both causes, and no answer holds for it
    edit(&mut r, "w", &w.c, "C stands firm.");
    let v = whole(&r, "w");
    let both = npi(&w.s, &[&w.a, &w.c]);
    assert_ne!(one, both);
    assert!(items(&v).iter().all(|i| i["id"] != one), "{v:#}");
    let s = row(&v, &both);
    assert_eq!(s["causes"], json!(sorted(&[&w.a, &w.c])));
    assert_eq!((&s["state"], s.get("answer")), (&json!("open"), None));
    assert_eq!(lapse_notes(&v), 1, "{v:#}");

    // answered again, a content change of either cause lapses it; the id stays
    answer(&mut r, "w", &[ans(&both, PlanAct::Defer, Some("later"))]);
    assert_eq!(row(&whole(&r, "w"), &both)["state"], "deferred");
    edit(&mut r, "w", &w.c, "C stands firmer.");
    let v = whole(&r, "w");
    let s = row(&v, &both);
    assert_eq!((&s["state"], s.get("answer")), (&json!("open"), None));
    assert_eq!(lapse_notes(&v), 1, "{v:#}");
    // no cell keeps a part of the answer: t was never answered and s is open
    assert_eq!(v["counts"]["closed"], 0);
    assert_eq!(v["counts"]["deferred"], 0);
}

/// Counts, pages and the paging cursor go by logical item: two causes on six subjects are six
/// items, not twelve, each page shows a complete item, and every cause stays on its item.
#[test]
fn r614_group_counts_and_pages_are_logical() {
    let (_d, mut r) = project();
    let w = siblings(&mut r, 4);
    edit_both(&mut r, "w", &w);
    let v = whole(&r, "w");
    assert_eq!(items(&v).len(), 6, "{v:#}");
    assert_eq!(v["counts"]["open"], 6);
    assert_eq!(
        v["counts"]["by_kind"]["confirm"],
        json!({"open": 6, "closed": 0, "deferred": 0})
    );
    let causes = json!(sorted(&[&w.a, &w.c]));
    let mut subjects = vec![w.s.clone(), w.t.clone()];
    subjects.extend(w.extra.iter().cloned());
    subjects.sort();
    // one item a page
    let mut q = PlanQuery {
        view: Some("w".into()),
        max_tokens: Some(0),
        ..Default::default()
    };
    let mut seen: Vec<String> = vec![];
    loop {
        let p = plan(&r, &q);
        assert_eq!(items(&p).len(), 1, "{p:#}");
        assert_eq!(p["counts"], v["counts"]);
        let i = &items(&p)[0];
        assert_eq!(i["causes"], causes);
        seen.push(i["subject"].as_str().unwrap().to_string());
        match p.get("next") {
            Some(n) => {
                q = PlanQuery {
                    page: Some(n.as_str().unwrap().to_string()),
                    max_tokens: Some(0),
                    ..Default::default()
                }
            }
            None => break,
        }
    }
    seen.sort();
    assert_eq!(seen, subjects);
    // a closed item still counts
    answer(
        &mut r,
        "w",
        &[ans(
            &npi(&w.s, &[&w.a, &w.c]),
            PlanAct::Confirm,
            Some("holds"),
        )],
    );
    let v = whole(&r, "w");
    assert_eq!(items(&v).len(), 6);
    assert_eq!(
        v["counts"]["by_kind"]["confirm"],
        json!({"open": 5, "closed": 1, "deferred": 0})
    );
}

/// D-TQ304: a cause whose edit only changes its references (a target, a label or the key mark)
/// owes its section no neighbor confirm; a change of the prose around them does. Declared
/// dependents of the cause keep their items either way.
#[test]
fn r614_reference_tokens_alone_make_no_section_neighbor() {
    let (_d, mut r) = project();
    let ids = seed(
        &mut r,
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s0", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$a", "parent": "$s0", "body": "A holds."},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s0", "body": "C stands."},
            {"op": "create", "type": "claim", "id": "$x", "parent": "$s0", "body": "X follows {{$a}} closely."},
            {"op": "create", "type": "claim", "id": "$s", "parent": "$s0", "body": "S waits."},
            {"op": "create", "type": "claim", "id": "$z", "parent": "$s0", "body": "Z keeps {{$c|the C rule}} near."},
            {"op": "create", "type": "section", "id": "$s1", "parent": "$d", "fields": {"title": "Uses"}},
            {"op": "create", "type": "claim", "id": "$y", "parent": "$s1", "body": "Y cites {{$x}}."}
        ]),
    );
    let (a, c, x, s, y) = (&ids["$a"], &ids["$c"], &ids["$x"], &ids["$s"], &ids["$y"]);
    let z = &ids["$z"];
    let neighbors = |v: &Value| -> Vec<String> {
        let mut out: Vec<String> = items(v)
            .iter()
            .filter(|i| i["edge"] == "neighbor")
            .map(|i| i["subject"].as_str().unwrap().to_string())
            .collect();
        out.sort();
        out
    };
    let declared = |v: &Value| -> Vec<(String, String)> {
        items(v)
            .iter()
            .filter(|i| i["edge"] != "neighbor")
            .map(|i| {
                (
                    i["subject"].as_str().unwrap().to_string(),
                    i["kind"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let mut siblings = vec![a.clone(), c.clone(), s.clone(), z.clone()];
    siblings.sort();

    // the reference moves from a to c, with no label and the same prose: no section confirm,
    // and y's declared confirm on x stays
    edit(&mut r, "w1", x, &format!("X follows {{{{{c}}}}} closely."));
    let v = whole(&r, "w1");
    assert_eq!(neighbors(&v), Vec::<String>::new(), "{v:#}");
    assert_eq!(declared(&v), [(y.clone(), "confirm".to_string())], "{v:#}");
    assert_eq!(row(&v, &pi(x, y, PlanKind::Confirm))["edge"], "references");

    // prose outside the reference changes: every sibling owes one
    edit(&mut r, "w2", x, &format!("X follows {{{{{a}}}}} loosely."));
    let v = whole(&r, "w2");
    assert_eq!(neighbors(&v), siblings, "{v:#}");
    assert_eq!(declared(&v), [(y.clone(), "confirm".to_string())], "{v:#}");

    // a new label is part of the reference: no section confirm
    edit(
        &mut r,
        "w3",
        x,
        &format!("X follows {{{{{a}|the A rule}}}} closely."),
    );
    let v = whole(&r, "w3");
    assert_eq!(neighbors(&v), Vec::<String>::new(), "{v:#}");
    assert_eq!(declared(&v), [(y.clone(), "confirm".to_string())], "{v:#}");

    // the marker is typed: text that spells a reference's label is not one
    edit(&mut r, "w4", x, "X follows the A rule closely.");
    assert_eq!(neighbors(&whole(&r, "w4")), siblings);

    // the key mark is part of the reference too
    edit(
        &mut r,
        "w5",
        x,
        &format!("X follows {{{{{a}|@key}}}} closely."),
    );
    let v = whole(&r, "w5");
    assert_eq!(neighbors(&v), Vec::<String>::new(), "{v:#}");
    assert_eq!(declared(&v), [(y.clone(), "confirm".to_string())], "{v:#}");

    // a label replaced, a label dropped, a label replaced by the key mark, a retarget with a new
    // label: none is prose
    let mut z_siblings = vec![a.clone(), c.clone(), s.clone(), x.clone()];
    z_siblings.sort();
    for (view, body) in [
        ("w6", format!("Z keeps {{{{{c}|another C rule}}}} near.")),
        ("w7", format!("Z keeps {{{{{c}}}}} near.")),
        ("w8", format!("Z keeps {{{{{c}|@key}}}} near.")),
        ("w9", format!("Z keeps {{{{{a}|the A rule}}}} near.")),
    ] {
        edit(&mut r, view, z, &body);
        let v = whole(&r, view);
        assert_eq!(neighbors(&v), Vec::<String>::new(), "{view}: {v:#}");
    }

    // prose beside a labelled reference still counts
    edit(
        &mut r,
        "w10",
        z,
        &format!("Z keeps {{{{{c}|the C rule}}}} far."),
    );
    assert_eq!(neighbors(&whole(&r, "w10")), z_siblings);
}

/// D-XDWH6: an open neighbor update takes confirm with a reason, or defer; the confirm closes
/// it, raises no deferral card and seals as confirmed. A declared update still takes defer only.
#[test]
fn r614_neighbor_update_confirms_without_a_deferral() {
    let (_d, mut r) = project();
    let ids = seed(
        &mut r,
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "nb", "title": "nb", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s0", "parent": "$d", "fields": {"title": "Terms"}},
            {"op": "create", "type": "entity", "id": "$e", "parent": "$s0", "fields": {"name": "Ledger"}},
            {"op": "create", "type": "section", "id": "$s1", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$a", "parent": "$s1", "body": "A keeps 30 days.",
             "links": {"describes": [{"target": "$e"}]}},
            {"op": "create", "type": "section", "id": "$s2", "parent": "$d", "fields": {"title": "Uses"}},
            {"op": "create", "type": "claim", "id": "$p", "parent": "$s2", "body": "P keeps 30 days.",
             "links": {"describes": [{"target": "$e"}]}},
            {"op": "create", "type": "claim", "id": "$q", "parent": "$s2", "body": "Q waits 30 days per {{$a}}."}
        ]),
    );
    let (a, p, q) = (&ids["$a"], &ids["$p"], &ids["$q"]);
    edit(&mut r, "w", a, "A keeps 60 days.");
    let v = whole(&r, "w");
    let nu = pi(a, p, PlanKind::Update);
    let du = pi(a, q, PlanKind::Update);
    assert_eq!(
        row(&v, &nu),
        &json!({"id": nu, "kind": "update", "subject": p, "cause": a, "causes": [a],
                "edge": "neighbor", "state": "open"})
    );
    assert_eq!(row(&v, &du)["edge"], "references");
    let before = log_state(&r);
    // done and dismiss do not answer it; a confirm needs a reason
    expect_err(
        r.answer_plan(&writer(), "w", &[ans(&nu, PlanAct::Done, None)])
            .unwrap_err(),
        E_BAD_INPUT,
        &format!("plan item {nu} for {p} (update, open) does not allow done"),
        &rdy_engine::plan::api::act_fix_on(PlanKind::Update, "neighbor"),
    );
    let e = r
        .answer_plan(&writer(), "w", &[ans(&nu, PlanAct::Dismiss, Some("no"))])
        .unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str()),
        (
            E_PLAN_ITEM,
            format!("plan item {nu} for {p} (update, open) does not allow dismiss").as_str()
        )
    );
    expect_err(
        r.answer_plan(&writer(), "w", &[ans(&nu, PlanAct::Confirm, Some(" "))])
            .unwrap_err(),
        E_BAD_INPUT,
        &format!("plan item {nu} for {p} (update, open) needs a reason of 1 to 2000 characters"),
        "give a reason of 1 to 2000 characters",
    );
    // a declared update takes defer only
    expect_err(
        r.answer_plan(&writer(), "w", &[ans(&du, PlanAct::Confirm, Some("x"))])
            .unwrap_err(),
        E_BAD_INPUT,
        &format!("plan item {du} for {q} (update, open) does not allow confirm"),
        &rdy_engine::plan::api::act_fix(PlanKind::Update),
    );
    assert_eq!(log_state(&r), before, "a refused answer writes nothing");
    assert_eq!(
        rdy_engine::plan::allowed_acts_on(PlanKind::Update, "neighbor"),
        [PlanAct::Confirm, PlanAct::Defer]
    );
    assert_eq!(
        rdy_engine::plan::allowed_acts_on(PlanKind::Update, "references"),
        [PlanAct::Defer]
    );

    // defer, then a reasoned confirm replaces it
    answer(&mut r, "w", &[ans(&nu, PlanAct::Defer, Some("later"))]);
    assert_eq!(row(&whole(&r, "w"), &nu)["state"], "deferred");
    answer(
        &mut r,
        "w",
        &[
            ans(&nu, PlanAct::Confirm, Some("P keeps its own 30 days")),
            ans(&du, PlanAct::Defer, Some("q follows later")),
        ],
    );
    let v = whole(&r, "w");
    let u = row(&v, &nu);
    assert_eq!(
        (&u["state"], &u["answer"]["act"], &u["answer"]["reason"]),
        (
            &json!("closed"),
            &json!("confirm"),
            &json!("P keeps its own 30 days")
        )
    );
    // the propose raises a deferral card for q's update only
    let info = propose(&mut r, "w");
    let card = format!("defer:{}", info.r#ref);
    let queue = r
        .read()
        .pending(&rdy_engine::pending::PendingQuery {
            person: approver().actor.clone(),
            session_ref: None,
            max_tokens: rdy_engine::pending::CARD_MAX_TOKENS,
        })
        .unwrap();
    let defer = queue
        .items
        .iter()
        .find(|i| i.r#ref == card)
        .unwrap_or_else(|| panic!("no {card}: {queue:#?}"));
    let Some(rdy_engine::pending::PlanCardBinding::Deferrals { items, .. }) = &defer.plan_binding
    else {
        panic!("{defer:#?}")
    };
    assert_eq!(
        items.iter().map(|b| b.item).collect::<Vec<_>>(),
        [item_hash(&id(a), q, PlanKind::Update)]
    );
    // accept it and land: the seal keeps the neighbor update confirmed
    let s = approver();
    r.answer(
        &s,
        &s.actor,
        rdy_engine::answer::AnswerRequest {
            r#ref: card,
            option: "o1".into(),
            ..Default::default()
        },
    )
    .unwrap();
    common::confirm_exceptions(&mut r, &approver(), &info);
    let l = r.land(&approver(), &info.id).unwrap();
    let sealed = plan(
        &r,
        &PlanQuery {
            landing: Some(l),
            ..Default::default()
        },
    );
    let u = row(&sealed, &nu);
    assert_eq!(
        (&u["kind"], &u["edge"], &u["outcome"], &u["causes"]),
        (
            &json!("update"),
            &json!("neighbor"),
            &json!("confirmed"),
            &json!([a])
        )
    );
    assert_eq!(row(&sealed, &du)["outcome"], "deferred");
}

/// `{group: {edge: neighbor}, act: confirm, repin: true}` matches neighbor confirms and neighbor
/// updates: it repins only the confirm subjects that cite their cause, and the updates take
/// the reasoned confirm. One invalid member refuses the whole call with nothing written.
#[test]
fn r614_mixed_neighbor_repin_is_atomic() {
    let (_d, mut r) = project();
    let ids = seed(
        &mut r,
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "nb", "title": "nb", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s0", "parent": "$d", "fields": {"title": "Terms"}},
            {"op": "create", "type": "entity", "id": "$e", "parent": "$s0", "fields": {"name": "Ledger"}},
            {"op": "create", "type": "section", "id": "$s1", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$a", "parent": "$s1", "body": "A keeps 30 days.",
             "links": {"describes": [{"target": "$e"}]}},
            {"op": "create", "type": "claim", "id": "$p", "parent": "$s1", "body": "Wait 30 days per {{$a}}."},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s1", "body": "C stands."},
            {"op": "create", "type": "section", "id": "$s2", "parent": "$d", "fields": {"title": "Uses"}},
            {"op": "create", "type": "claim", "id": "$u", "parent": "$s2", "body": "U keeps 30 days.",
             "links": {"describes": [{"target": "$e"}]}}
        ]),
    );
    let (a, p, c, u) = (&ids["$a"], &ids["$p"], &ids["$c"], &ids["$u"]);
    edit(&mut r, "w", a, "A keeps 60 days.");
    let v = whole(&r, "w");
    let (pn, cn) = (npi(p, &[a]), npi(c, &[a]));
    let (un, pu) = (pi(a, u, PlanKind::Update), pi(a, p, PlanKind::Update));
    for (item, kind, edge) in [
        (&pn, "confirm", "neighbor"),
        (&cn, "confirm", "neighbor"),
        (&un, "update", "neighbor"),
        (&pu, "update", "references"),
    ] {
        let i = row(&v, item);
        assert_eq!((&i["kind"], &i["edge"]), (&json!(kind), &json!(edge)));
    }
    assert_eq!(items(&v).len(), 4, "{v:#}");

    // one invalid member: p's declared update takes no confirm, so nothing is written, not even
    // the repin
    let before = log_state(&r);
    let changes = r.read().included("w").len();
    let e = r
        .answer_plan_specs(
            &writer(),
            "w",
            &[
                group_spec(neighbor_group(), PlanAct::Confirm, Some("holds"), true),
                item_spec(&pu, PlanAct::Confirm, Some("holds")),
            ],
        )
        .unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str()),
        (
            E_BAD_INPUT,
            format!("plan item {pu} for {p} (update, open) does not allow confirm").as_str()
        )
    );
    // a confirm group with no reason is refused whole too
    let e = r
        .answer_plan_specs(
            &writer(),
            "w",
            &[group_spec(neighbor_group(), PlanAct::Confirm, None, true)],
        )
        .unwrap_err();
    assert_eq!(e.code, E_BAD_INPUT, "{e}");
    assert_eq!(log_state(&r), before, "a refused call writes nothing");
    assert_eq!(r.read().included("w").len(), changes);

    // the whole group: one repin change for p only, then the answers
    let h = r
        .answer_plan_specs(
            &writer(),
            "w",
            &[group_spec(
                neighbor_group(),
                PlanAct::Confirm,
                Some("holds"),
                true,
            )],
        )
        .unwrap();
    let included = r.read().included("w");
    assert_eq!(included.len(), changes + 1, "one repin change");
    let change = r.store().change(included.last().unwrap()).unwrap();
    let repinned: Vec<String> = change
        .ops
        .iter()
        .map(|op| op.block_id().to_string())
        .collect();
    assert_eq!(repinned, std::slice::from_ref(p));
    let stored = r.read().reader().plan(&h).unwrap();
    let mut got: Vec<Hash> = stored.answers.iter().map(|a| a.item).collect();
    got.sort();
    let mut want = vec![
        item_hash(&id(a), p, PlanKind::Confirm),
        item_hash(&id(a), c, PlanKind::Confirm),
        item_hash(&id(a), u, PlanKind::Update),
    ];
    want.sort();
    assert_eq!(got, want);
    assert!(stored.answers.iter().all(|x| x.act == PlanAct::Confirm));
    let v = whole(&r, "w");
    let nu = row(&v, &un);
    assert_eq!(
        (&nu["state"], &nu["answer"]["act"]),
        (&json!("closed"), &json!("confirm"))
    );
    assert_eq!(row(&v, &cn)["state"], "closed");
    assert_eq!(row(&v, &pu)["state"], "open", "the declared update stays");
}

/// O7: each refusal names the resolved logical item, its subject, kind and state, with the
/// branch's own code and fix; an unmatched input keeps the unmatched-id text.
#[test]
fn r614_refusals_name_the_resolved_item() {
    let (_d, mut r) = project();
    let ids = seed(
        &mut r,
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s0", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$a", "parent": "$s0", "body": "A holds."},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s0", "body": "C stands."},
            {"op": "create", "type": "claim", "id": "$s", "parent": "$s0", "body": "S waits."},
            {"op": "create", "type": "section", "id": "$s1", "parent": "$d", "fields": {"title": "Uses"}},
            {"op": "create", "type": "claim", "id": "$b", "parent": "$s1", "body": "B builds on {{$a}}."}
        ]),
    );
    let (a, c, s, b) = (&ids["$a"], &ids["$c"], &ids["$s"], &ids["$b"]);
    put(
        &mut r,
        "w",
        json!([
            {"op": "update", "id": a, "body": "A holds firmly."},
            {"op": "update", "id": c, "body": "C stands firm."}
        ]),
    );
    // a repin closes b's declared confirm
    put(
        &mut r,
        "w",
        json!([{"op": "repin", "id": b, "targets": [a]}]),
    );
    let item = npi(s, &[a, c]);
    let declared = pi(a, b, PlanKind::Confirm);
    let v = whole(&r, "w");
    assert_eq!(row(&v, &declared)["how"], "repinned");
    let open = v["counts"]["open"].as_u64().unwrap();
    let before = log_state(&r);
    let one = |r: &mut Rdy, item: &str, act, reason: Option<&str>| {
        r.answer_plan(&writer(), "w", &[ans(item, act, reason)])
            .unwrap_err()
    };
    // a computed close
    expect_err(
        one(&mut r, &declared, PlanAct::Defer, Some("later")),
        E_PLAN_ITEM,
        &format!("plan item {declared} for {b} (confirm) is already closed: repinned"),
        &format!("{PLAN_ITEM_FIX} Open items: {open}."),
    );
    // a disallowed act, and the dismiss and missing-reason branches
    expect_err(
        one(&mut r, &item, PlanAct::Done, None),
        E_BAD_INPUT,
        &format!("plan item {item} for {s} (confirm, open) does not allow done"),
        "confirm items take: confirm or defer",
    );
    expect_err(
        one(&mut r, &item, PlanAct::Dismiss, Some("no")),
        E_PLAN_ITEM,
        &format!("plan item {item} for {s} (confirm, open) does not allow dismiss"),
        "confirm items take: confirm or defer",
    );
    expect_err(
        one(&mut r, &item, PlanAct::Confirm, None),
        E_BAD_INPUT,
        &format!("plan item {item} for {s} (confirm, open) needs a reason of 1 to 2000 characters"),
        "give a reason of 1 to 2000 characters",
    );
    // an unmatched input invents no subject
    expect_err(
        one(&mut r, "pi-ffffffffffffffff", PlanAct::Defer, Some("x")),
        E_PLAN_ITEM,
        "pi-ffffffffffffffff is not an item of the change plan for view:w",
        &format!("{PLAN_ITEM_FIX} Open items: {open}."),
    );
    assert_eq!(log_state(&r), before, "no refusal wrote anything");
    // the state the refusal names is the current one
    answer(&mut r, "w", &[ans(&item, PlanAct::Defer, Some("later"))]);
    expect_err(
        one(&mut r, &item, PlanAct::Done, None),
        E_BAD_INPUT,
        &format!("plan item {item} for {s} (confirm, deferred) does not allow done"),
        "confirm items take: confirm or defer",
    );
}

/// A grouped deferral binds every cell: the deferral card lists each cell's own facts in item
/// hash order, each bound to the aggregate evidence; a change of either cause lapses it.
#[test]
fn r614_grouped_deferral_binds_every_cause() {
    for changed in [0, 1] {
        let (_d, mut r) = project();
        let w = siblings(&mut r, 0);
        edit_both(&mut r, "w", &w);
        let item = npi(&w.s, &[&w.a, &w.c]);
        answer(&mut r, "w", &[ans(&item, PlanAct::Defer, Some("later"))]);
        let info = propose(&mut r, "w");
        let card = format!("defer:{}", info.r#ref);
        let queue = r
            .read()
            .pending(&rdy_engine::pending::PendingQuery {
                person: approver().actor.clone(),
                session_ref: None,
                max_tokens: rdy_engine::pending::CARD_MAX_TOKENS,
            })
            .unwrap();
        let defer = queue
            .items
            .iter()
            .find(|i| i.r#ref == card)
            .unwrap_or_else(|| panic!("no {card}: {queue:#?}"));
        let Some(rdy_engine::pending::PlanCardBinding::Deferrals { items: bound, .. }) =
            &defer.plan_binding
        else {
            panic!("{defer:#?}")
        };
        let mut cells: Vec<(Hash, String)> = [&w.a, &w.c]
            .iter()
            .map(|c| (item_hash(&id(c), &w.s, PlanKind::Confirm), c.to_string()))
            .collect();
        cells.sort();
        assert_eq!(
            bound
                .iter()
                .map(|b| (b.item, b.cause.to_string()))
                .collect::<Vec<_>>(),
            cells
        );
        let ev = evidence(&r, "w", &w.s, &[&w.a, &w.c]);
        for b in bound {
            assert_eq!(b.subject, w.s);
            assert_eq!(b.kind, PlanKind::Confirm);
            assert_eq!(b.subject_hash, Some(content(&r, "w", &w.s)));
            assert_eq!(b.cause_hash, content(&r, "w", b.cause.as_str()));
            assert_eq!(b.answer.cause, ev);
            assert_eq!(b.answer.reason.as_deref(), Some("later"));
        }
        // each cell's own fact, in item hash order
        let after: Vec<String> = defer
            .facts
            .iter()
            .filter(|f| f.name.contains("(after "))
            .map(|f| f.name.to_string())
            .collect();
        let want: Vec<String> = cells
            .iter()
            .map(|(_, c)| format!("{} (after {c})", w.s))
            .collect();
        assert_eq!(after, want, "{defer:#?}");

        // either cause changes: the answer lapses and the next version has no deferral
        let cause = [&w.a, &w.c][changed];
        edit(&mut r, "w", cause, "Changed again.");
        let v = whole(&r, "w");
        let s = row(&v, &item);
        assert_eq!((&s["state"], s.get("answer")), (&json!("open"), None));
        assert_eq!(lapse_notes(&v), 1, "{v:#}");
        let next = propose(&mut r, "w");
        let queue = r
            .read()
            .pending(&rdy_engine::pending::PendingQuery {
                person: approver().actor.clone(),
                session_ref: None,
                max_tokens: rdy_engine::pending::CARD_MAX_TOKENS,
            })
            .unwrap();
        let card = format!("defer:{}", next.r#ref);
        assert!(queue.items.iter().all(|i| i.r#ref != card), "{queue:#?}");
    }
}

/// A `cq-` id resolves to its cell, then to the cell's logical item: two aliases of one group
/// are one item, and its answer covers every cell. A landing and a decision read keep the
/// complete group.
#[test]
fn r614_alias_and_decision_reads_keep_complete_groups() {
    let (_d, mut r) = project();
    let w = siblings(&mut r, 0);
    let home = seed(
        &mut r,
        json!([
            {"op": "create", "type": "doc", "id": "$log", "fields": {"name": "log", "title": "Log", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$ls", "parent": "$log", "fields": {"title": "Decisions"}}
        ]),
    );
    let written = edit_both(&mut r, "w", &w);
    let decision = r
        .decide(
            &writer(),
            "w",
            rdy_engine::DecisionInput {
                parent: home["$ls"].clone(),
                statement: "Keep the rules short".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .created["$decision"]
        .clone();
    let item = npi(&w.s, &[&w.a, &w.c]);
    // the write's consequence id for s names one of its causes: it resolves to that cell, then
    // to the cell's logical item
    let st = r.read();
    let change: Hash = written.change.parse().unwrap();
    let report = st
        .consequences(&Scope::View("w".into()), &change, None)
        .unwrap();
    let on_s = report
        .items
        .iter()
        .find(|c| c.block == w.s)
        .unwrap_or_else(|| panic!("no consequence on {}: {report:#?}", w.s));
    assert!([&w.a, &w.c].contains(&&on_s.because.changed), "{on_s:#?}");
    let cq_s = on_s.id.clone();
    drop(st);
    let dup = |e: RdyError| {
        expect_err(
            e,
            E_BAD_INPUT,
            &format!("duplicate plan answer for {item}"),
            "answer each item once per call",
        )
    };
    let before = log_state(&r);
    for pair in [[&cq_s, &item], [&item, &cq_s]] {
        dup(r
            .answer_plan(
                &writer(),
                "w",
                &[
                    ans(pair[0], PlanAct::Confirm, Some("x")),
                    ans(pair[1], PlanAct::Confirm, Some("y")),
                ],
            )
            .unwrap_err());
    }
    // a group and an explicit item of it are one item too
    dup(r
        .answer_plan_specs(
            &writer(),
            "w",
            &[
                group_spec(neighbor_group(), PlanAct::Confirm, Some("x"), false),
                item_spec(&cq_s, PlanAct::Confirm, Some("y")),
            ],
        )
        .unwrap_err());
    assert_eq!(log_state(&r), before);
    // one alias answers the whole group
    let h = answer(
        &mut r,
        "w",
        &[ans(&cq_s, PlanAct::Confirm, Some("S holds"))],
    );
    let stored = r.read().reader().plan(&h).unwrap();
    let mut got: Vec<Hash> = stored.answers.iter().map(|a| a.item).collect();
    got.sort();
    let mut want: Vec<Hash> = [&w.a, &w.c]
        .iter()
        .map(|c| item_hash(&id(c), &w.s, PlanKind::Confirm))
        .collect();
    want.sort();
    assert_eq!(got, want);
    answer(
        &mut r,
        "w",
        &[ans(
            &npi(&w.t, &[&w.a, &w.c]),
            PlanAct::Confirm,
            Some("T holds"),
        )],
    );
    let l = land(&mut r, "w");

    // the landing seals the complete group, confirmed
    let sealed = plan(
        &r,
        &PlanQuery {
            landing: Some(l.clone()),
            ..Default::default()
        },
    );
    let s = row(&sealed, &item);
    assert_eq!(
        (&s["causes"], &s["outcome"], &s["edge"]),
        (
            &json!(sorted(&[&w.a, &w.c])),
            &json!("confirmed"),
            &json!("neighbor")
        )
    );
    assert_eq!(items(&sealed).len(), 2, "{sealed:#}");
    // the decision read counts logical items, from the same seal
    let d = plan(
        &r,
        &PlanQuery {
            decision: Some(decision.clone()),
            ..Default::default()
        },
    );
    let rows = items(&d);
    assert_eq!(rows.len(), 1, "{d:#}");
    assert_eq!(rows[0]["landing"], l);
    assert_eq!(rows[0]["items"], 2);
    assert_eq!(rows[0]["outcomes"]["confirmed"], 2);
    assert_eq!(d["counts"], sealed["counts"]);
}
