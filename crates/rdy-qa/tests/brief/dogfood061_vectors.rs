//! D-HWBH0: a covered decision's statement and body find live content neighbors by the same
//! bounded vector advice that content blocks use. The decision's operand is lexical only; the 0.25
//! floor, the exact-score order, the owner rule and the work budget are shared. A decision shares
//! the briefing's twenty sources and a write's ten created sources, and a created decision keeps
//! five rows. Advice creates no consequence, plan item or suspect.
use rdy_engine::brief::{Briefing, Coverage, VectorNeighbor};
use rdy_engine::consequence::write_and_report;
use rdy_engine::engine::Local;
use rdy_engine::plan::api::PlanQuery;
use rdy_engine::vector_neighbors::{AdviceCut, vector_neighbors_in};
use rdy_engine::vectors::{Doc, SourceLimits, VectorBudget, WeightScope, score_pair};
use rdy_engine::*;
use rdy_model::{Block, BlockId, Link};
use rdy_qa::daemon::Served;
use rdy_qa::fixtures::*;
use rdy_qa::mcp::McpClient;
use serde_json::{Value, json};

const VIEW: &str = "w";

fn view() -> Scope {
    Scope::View(VIEW.into())
}

fn id(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

fn blk(i: &str, ty: &str, parent: &str, order: &str, body: &str) -> Block {
    raw(i, ty, Some(parent), order, &[], body)
}

fn doc(i: &str, name: &str, order: &str) -> Block {
    raw(
        i,
        "doc",
        None,
        order,
        &[("name", name), ("title", name), ("doc_type", "overview")],
        "",
    )
}

/// A root decision with its statement and body, and `extra` fields beside them.
fn dec(i: &str, order: &str, statement: &str, body: &str, extra: &[(&str, &str)]) -> Block {
    let mut fields = vec![("statement", statement), ("status", "proposed")];
    fields.extend_from_slice(extra);
    raw(i, "decision", None, order, &fields, body)
}

fn link(b: &mut Block, name: &str, target: &str) {
    b.links.entry(name.to_string()).or_default().push(Link {
        target: id(target),
        part: None,
    });
}

fn cov(ids: &[&str]) -> Coverage {
    Coverage {
        ids: ids.iter().map(|s| s.to_string()).collect(),
        path: None,
    }
}

fn brief(r: &Rdy, ids: &[&str]) -> Briefing {
    r.read().brief(&view(), &cov(ids), Some(1_000_000)).unwrap()
}

fn of<'a>(b: &'a Briefing, source: &str) -> Vec<&'a str> {
    b.vector_neighbors
        .iter()
        .filter(|v| v.r#for == source)
        .map(|v| v.block.as_str())
        .collect()
}

/// A project with `blocks` in view `w`.
fn world(blocks: Vec<Block>) -> (tempfile::TempDir, Rdy) {
    let (d, mut r) = project();
    raw_commit(&mut r, VIEW, blocks);
    (d, r)
}

/// Doc `alpha` (d-0000A) with section s-0000A holding c-00001, and doc `beta` (d-0000B) with
/// section s-0000B holding the claims that share words with a decision: c-00002 zebra walrus yak,
/// c-00003 otter moose newt, c-00004 quokka numbat wombat.
fn base() -> Vec<Block> {
    vec![
        doc("d-0000A", "alpha", "a1"),
        blk("s-0000A", "section", "d-0000A", "a1", ""),
        blk("c-00001", "claim", "s-0000A", "a1", "kiwi lemon"),
        doc("d-0000B", "beta", "a2"),
        blk("s-0000B", "section", "d-0000B", "a1", ""),
        blk("c-00002", "claim", "s-0000B", "a1", "zebra walrus yak"),
        blk("c-00003", "claim", "s-0000B", "a2", "otter moose newt"),
        blk("c-00004", "claim", "s-0000B", "a3", "quokka numbat wombat"),
    ]
}

#[test]
fn r618_decision_advice_uses_statement_and_body_only() {
    // two decisions that read the same in statement and body; every other field and link differs,
    // in words that no content block holds, so the corpus weights are the same
    let plain = |statement: &str, body: &str| {
        let mut b = base();
        b.push(dec(
            "D-0000D",
            "a1",
            statement,
            body,
            &[
                ("title", "gamma delta"),
                ("why", "epsilon zeta"),
                ("recommendation", "eta theta"),
            ],
        ));
        b.push(dec("D-0000E", "a2", "iota kappa", "", &[]));
        b
    };
    let busy = |statement: &str, body: &str| {
        let mut b = base();
        let mut d = dec(
            "D-0000D",
            "a1",
            statement,
            body,
            &[
                ("title", "lambda sigma"),
                ("why", "omicron upsilon"),
                ("recommendation", "chi psi"),
                ("owner", "tau phi"),
            ],
        );
        link(&mut d, "refines", "D-0000E");
        link(&mut d, "affects", "d-0000B");
        b.push(d);
        b.push(dec("D-0000E", "a2", "iota kappa", "", &[]));
        b
    };
    let (_a, a) = world(plain("zebra walrus", ""));
    let (_b, b) = world(busy("zebra walrus", ""));
    let ra = brief(&a, &["D-0000D"]);
    let rb = brief(&b, &["D-0000D"]);
    assert_eq!(of(&ra, "D-0000D"), ["c-00002"], "{:?}", ra.vector_neighbors);
    // title, why, tracking fields and links outside the candidate set move no row or score
    let exact = |v: &[VectorNeighbor]| serde_json::to_string(v).unwrap();
    assert_eq!(
        exact(&ra.vector_neighbors),
        exact(&rb.vector_neighbors),
        "unrelated fields changed the advice"
    );
    assert_eq!(ra.vector_neighbors_skipped, 0);
    // a statement of other words finds other content
    let (_c, c) = world(plain("otter moose", ""));
    assert_eq!(of(&brief(&c, &["D-0000D"]), "D-0000D"), ["c-00003"]);
    // so does a body: the statement shares nothing, the body does
    let (_e, e) = world(plain("kappa", "quokka numbat"));
    assert_eq!(of(&brief(&e, &["D-0000D"]), "D-0000D"), ["c-00004"]);
    // the same advice at the body alone, and the decision's own words never name the decision
    let (_f, f) = world(plain("", "quokka numbat wombat"));
    let rf = brief(&f, &["D-0000D"]);
    assert_eq!(of(&rf, "D-0000D"), ["c-00004"]);
    assert!(rf.vector_neighbors.iter().all(|v| v.links.is_empty()));
}

/// Twenty-one corpus claims `qzx<k>` in doc beta, k in 0..22, one for each source below.
fn targets() -> Vec<Block> {
    let mut b = vec![
        doc("d-0000A", "alpha", "a1"),
        doc("d-0000B", "beta", "a2"),
        blk("s-0000B", "section", "d-0000B", "a1", ""),
    ];
    for k in 0..22 {
        b.push(blk(
            &format!("c-{:05}", 100 + k),
            "claim",
            "s-0000B",
            &format!("a{k:02}"),
            &format!("qzx{k:02}"),
        ));
    }
    b
}

#[test]
fn r618_decisions_share_the_twenty_and_ten_source_limits() {
    // a briefing: ten content blocks and ten decisions score; an eleventh content block makes
    // 21, which scores none and counts them all
    let mut blocks = targets();
    let mut ids = vec![];
    for k in 0..11 {
        let s = format!("s-{:05}", 200 + k);
        let c = format!("c-{:05}", 300 + k);
        blocks.push(blk(&s, "section", "d-0000A", &format!("a{k:02}"), ""));
        blocks.push(blk(&c, "claim", &s, "a1", &format!("qzx{k:02}")));
        ids.push(c);
    }
    for k in 0..10 {
        let d = format!("D-{:05}", 400 + k);
        blocks.push(dec(
            &d,
            &format!("a{k:02}"),
            &format!("qzx{:02}", 11 + k),
            "",
            &[],
        ));
        ids.push(d);
    }
    let (_d, r) = world(blocks);
    let refs = |n: usize| -> Vec<&str> {
        // the first ten claims, then the decisions, then the eleventh claim
        let mut v: Vec<&str> = ids[..10].iter().map(String::as_str).collect();
        v.extend(ids[11..].iter().map(String::as_str));
        if n == 21 {
            v.push(&ids[10]);
        }
        v
    };
    let twenty = brief(&r, &refs(20));
    assert_eq!(twenty.vector_neighbors_skipped, 0);
    let fors: std::collections::BTreeSet<&str> = twenty
        .vector_neighbors
        .iter()
        .map(|v| v.r#for.as_str())
        .collect();
    assert_eq!(fors.len(), 20, "{:?}", twenty.vector_neighbors);
    assert_eq!(twenty.vector_neighbors.len(), 20);
    let all = brief(&r, &refs(21));
    assert!(all.vector_neighbors.is_empty());
    assert_eq!(all.vector_neighbors_skipped, 21);
    // the same count with decisions only: 21 decisions score none
    let mut blocks = targets();
    let mut decisions = vec![];
    for k in 0..21 {
        let d = format!("D-{:05}", 400 + k);
        blocks.push(dec(&d, &format!("a{k:02}"), &format!("qzx{k:02}"), "", &[]));
        decisions.push(d);
    }
    let (_e, r) = world(blocks);
    let refs: Vec<&str> = decisions.iter().map(String::as_str).collect();
    let b = brief(&r, &refs[..20]);
    assert_eq!(
        (b.vector_neighbors.len(), b.vector_neighbors_skipped),
        (20, 0)
    );
    let b = brief(&r, &refs);
    assert_eq!(b.vector_neighbors.len(), 0);
    assert_eq!(b.vector_neighbors_skipped, 21);

    // a write: the first ten created sources score, whatever their kind; the eleventh counts
    for decision_tenth in [true, false] {
        let (_f, mut r) = project();
        let mut b = targets();
        b.push(blk("s-0000N", "section", "d-0000A", "a1", ""));
        raw_commit(&mut r, VIEW, b);
        let e = Local::new(r);
        let mut ops = vec![];
        for k in 0..11 {
            // creation positions 10 and 11 are index 9 and 10
            let is_decision = if k == 9 {
                decision_tenth
            } else if k == 10 {
                !decision_tenth
            } else {
                k % 2 == 0
            };
            ops.push(if is_decision {
                json!({"op": "create", "type": "decision", "id": format!("${k}"),
                       "fields": {"statement": format!("qzx{k:02}"), "status": "proposed", "needs_content": false}})
            } else {
                json!({"op": "create", "type": "claim", "id": format!("${k}"),
                       "parent": "s-0000N", "body": format!("qzx{k:02}")})
            });
        }
        let v = write_report(&e, json!(ops));
        let rows = rows_of(&v);
        let fors: Vec<String> = (0..10).map(|k| made(&v, &format!("${k}"))).collect();
        let mut got: Vec<String> = rows
            .iter()
            .map(|r| r["for"].as_str().unwrap().to_string())
            .collect();
        got.sort();
        let mut want = fors.clone();
        want.sort();
        assert_eq!(got, want, "{v:#}");
        assert_eq!(v["vector_neighbors_skipped"], json!(1), "{v:#}");
    }
}

fn write_report(e: &Local, ops: Value) -> Value {
    let ops = parse_test_ops(ops).unwrap();
    write_and_report(e, VIEW, None, move |r| {
        r.write(
            &writer(),
            WriteRequest {
                view: VIEW.into(),
                ops,
                justification: None,
                message: String::new(),
            },
        )
    })
    .unwrap()
}

fn rows_of(v: &Value) -> Vec<Value> {
    v["vector_neighbors"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn made(v: &Value, p: &str) -> String {
    v["created"][p]
        .as_str()
        .unwrap_or_else(|| panic!("{p} in {v}"))
        .to_string()
}

/// Doc beta's heron claims, each a prefix of the source's six words, so the scores fall from
/// c-00201 to c-00206.
fn herons() -> Vec<Block> {
    let words = ["heron", "reed", "marsh", "pond", "bank", "shore"];
    let mut b = vec![
        doc("d-0000A", "alpha", "a1"),
        blk("s-0000A", "section", "d-0000A", "a1", ""),
        doc("d-0000B", "beta", "a2"),
        blk("s-0000B", "section", "d-0000B", "a1", ""),
        blk("s-0000N", "section", "d-0000A", "a9", ""),
    ];
    for (k, n) in [6, 5, 4, 3, 2].iter().enumerate() {
        b.push(blk(
            &format!("c-{:05}", 201 + k),
            "claim",
            "s-0000B",
            &format!("a{k}"),
            &words[..*n].join(" "),
        ));
    }
    // one that shares only the first word with the source and passes the floor with nothing
    b.push(blk("c-00206", "claim", "s-0000B", "a9", "heron lily"));
    b.push(dec(
        "D-0000X",
        "a9",
        "heron reed marsh pond bank shore",
        "",
        &[],
    ));
    b
}

#[test]
fn r618_created_decisions_keep_five_content_rows() {
    let (_d, r) = world(herons());
    let e = Local::new(r);
    let v = write_report(
        &e,
        json!([
            {"op": "create", "type": "decision", "id": "$d",
             "fields": {"statement": "heron reed marsh pond bank shore", "status": "proposed", "needs_content": false}},
            {"op": "create", "type": "claim", "id": "$c", "parent": "s-0000N",
             "body": "heron reed marsh pond bank shore"},
            {"op": "update", "id": "D-0000X",
             "fields": {"statement": "heron reed marsh pond bank shore again"}}
        ]),
    );
    let rows = rows_of(&v);
    let (d, c) = (made(&v, "$d"), made(&v, "$c"));
    let blocks_of = |s: &str| -> Vec<&str> {
        rows.iter()
            .filter(|r| r["for"] == s)
            .map(|r| r["block"].as_str().unwrap())
            .collect()
    };
    // five rows for a created decision, three for a created content block, in score order
    assert_eq!(
        blocks_of(&d),
        ["c-00201", "c-00202", "c-00203", "c-00204", "c-00205"],
        "{v:#}"
    );
    assert_eq!(blocks_of(&c), ["c-00201", "c-00202", "c-00203"], "{v:#}");
    // an updated decision is no source
    assert!(rows.iter().all(|r| r["for"] != "D-0000X"), "{v:#}");
    assert!(v.get("vector_neighbors_skipped").is_none(), "{v:#}");
    for r in &rows {
        // advice rows carry the receipt's keys only
        let mut keys: Vec<&str> = r.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            ["block", "doc", "for", "links", "score", "words"],
            "{r}"
        );
        assert!(r["score"].as_f64().unwrap() >= 0.25, "{r}");
    }
    // the updated decision alone: no row and no count
    let u = write_report(
        &e,
        json!([{"op": "update", "id": "D-0000X",
                "fields": {"statement": "heron reed marsh pond bank shore once more"}}]),
    );
    assert!(u.get("vector_neighbors").is_none(), "{u:#}");
    assert!(u.get("vector_neighbors_skipped").is_none(), "{u:#}");
}

#[test]
fn r618_linked_and_reached_content_stays_out() {
    let said = "heron reed marsh pond bank shore";
    let mut b = herons()
        .into_iter()
        .filter(|b| b.id.as_str() != "D-0000X" && !b.id.as_str().starts_with("c-"))
        .collect::<Vec<_>>();
    // the decisions: D1 refined by D2
    b.push(dec("D-0000D", "a1", said, "", &[]));
    let mut d2 = dec("D-0000E", "a2", said, "", &[]);
    link(&mut d2, "refines", "D-0000D");
    b.push(d2);
    // plain neighbor; a reference to D1; an implements link to D1; a decided_by link to D1; an
    // implements link to D2 only
    b.push(blk("c-00201", "claim", "s-0000B", "a1", said));
    b.push(blk(
        "c-00202",
        "claim",
        "s-0000B",
        "a2",
        &format!("{said} {{{{D-0000D}}}}"),
    ));
    let mut implements = blk("c-00203", "claim", "s-0000B", "a3", said);
    link(&mut implements, "implements", "D-0000D");
    b.push(implements);
    let mut decided = blk("c-00204", "claim", "s-0000B", "a4", said);
    link(&mut decided, "decided_by", "D-0000D");
    b.push(decided);
    let mut by_two = blk("c-00205", "claim", "s-0000B", "a5", said);
    link(&mut by_two, "implements", "D-0000E");
    b.push(by_two);
    let (_d, r) = world(b);
    let one = brief(&r, &["D-0000D"]);
    // D1: a reference, an implements and a decided_by link to it are edges; c-00205 and c-00201
    // are not tied to it. The refine of D2 is an edge from D2, not from any content block.
    let mut got = of(&one, "D-0000D");
    got.sort();
    assert_eq!(got, ["c-00201", "c-00205"], "{:?}", one.vector_neighbors);
    // D2 refines D1 and so reaches what D1 governs: c-00203 and c-00204. c-00205 has its own
    // edge to D2. The reference to D1 is no governance, so c-00202 stays a neighbor.
    let two = brief(&r, &["D-0000E"]);
    let mut got = of(&two, "D-0000E");
    got.sort();
    assert_eq!(got, ["c-00201", "c-00202"], "{:?}", two.vector_neighbors);
    // the reach is the briefing's own: D2's briefing lists it
    let reached: Vec<&str> = two
        .reaches
        .iter()
        .flat_map(|x| x.blocks.iter().map(String::as_str))
        .collect();
    assert_eq!(reached, ["c-00203", "c-00204"]);
}

#[test]
fn r618_advice_changes_no_plan_suspect_or_consequence() {
    let (_d, r) = world(herons());
    let e = Local::new(r);
    let suspects_before = serde_json::to_string(&e.read().suspects(&view()).unwrap()).unwrap();
    let plan_of = |e: &Local| {
        serde_json::to_string(
            &e.read()
                .change_plan(
                    &PlanQuery {
                        view: Some(VIEW.into()),
                        ..Default::default()
                    },
                    VIEW,
                )
                .unwrap(),
        )
        .unwrap()
    };
    let plan_before = plan_of(&e);
    let v = write_report(
        &e,
        json!([{"op": "create", "type": "decision", "id": "$d",
                "fields": {"statement": "heron reed marsh pond bank shore lagoon", "status": "proposed", "needs_content": false}}]),
    );
    let advised: Vec<String> = rows_of(&v)
        .iter()
        .map(|r| r["block"].as_str().unwrap().to_string())
        .collect();
    assert!(advised.len() >= 3, "{v:#}");
    // durable state: the advised blocks are in no suspect and no plan item, and the receipt's
    // consequences and on_change never name them
    let suspects = serde_json::to_string(&e.read().suspects(&view()).unwrap()).unwrap();
    let plan = plan_of(&e);
    let on_change = serde_json::to_string(&v["on_change"]).unwrap();
    let consequences = serde_json::to_string(&v["consequences"]).unwrap();
    for b in &advised {
        assert!(!suspects.contains(b.as_str()), "{b} in suspects");
        assert!(!plan.contains(b.as_str()), "{b} in the plan: {plan}");
        assert!(!on_change.contains(b.as_str()), "{b} in on_change");
        assert!(!consequences.contains(b.as_str()), "{b} in consequences");
    }
    assert_eq!(suspects, suspects_before);
    assert_eq!(
        plan.replace(&made(&v, "$d"), "$d"),
        plan_before.replace(&made(&v, "$d"), "$d")
    );
    // a briefing of the decision leaves every one of them alone too, and its token is the same
    // with and without the advice
    let d = made(&v, "$d");
    let first = e
        .read()
        .brief(&view(), &cov(&[&d]), Some(1_000_000))
        .unwrap();
    assert_eq!(first.vector_neighbors.len(), 2, "briefing rows");
    assert!(first.dependents.iter().all(|x| !advised.contains(&x.block)));
    assert_eq!(first.reaches.len(), 0);
}

#[test]
fn r618_guard_and_owner_rules_are_shared() {
    // D owns T1..T3 (T3 is cut by D's cap of two); C owns U. C scores T3 above the floor, but
    // an owner's cut never reassigns it.
    let mut b = vec![
        doc("d-0000A", "alpha", "a1"),
        blk("s-0000A", "section", "d-0000A", "a1", ""),
        blk("c-00001", "claim", "s-0000A", "a1", "kk ll mm"),
        doc("d-0000B", "beta", "a2"),
        blk("s-0000B", "section", "d-0000B", "a1", ""),
        blk("c-00011", "claim", "s-0000B", "a1", "aa bb cc dd"),
        blk("c-00012", "claim", "s-0000B", "a2", "aa bb cc dd"),
        blk("c-00013", "claim", "s-0000B", "a3", "aa bb cc dd kk"),
        blk("c-00014", "claim", "s-0000B", "a4", "kk ll mm"),
    ];
    b.push(dec("D-0000D", "a1", "aa bb cc dd", "", &[]));
    let (_d, r) = world(b);
    let both = brief(&r, &["c-00001", "D-0000D"]);
    assert_eq!(of(&both, "D-0000D"), ["c-00011", "c-00012"]);
    assert_eq!(of(&both, "c-00001"), ["c-00014"]);
    assert!(
        both.vector_neighbors.iter().all(|v| v.block != "c-00013"),
        "{:?}",
        both.vector_neighbors
    );
    assert_eq!(both.vector_neighbors_skipped, 0);
    // the premise: C scores c-00013 over the floor, and D scores it higher
    let st = r.read();
    let w = st.vector_weights(WeightScope::Read(&view())).unwrap();
    let mut budget = VectorBudget::briefing();
    let mut score = |s: &str| {
        score_pair(
            &w,
            Doc::Block(&id(s)),
            Doc::Block(&id("c-00013")),
            &mut budget,
        )
        .unwrap()
    };
    let (by_c, by_d) = (score("c-00001"), score("D-0000D"));
    assert!(by_c >= 0.25 && by_d > by_c, "{by_c} {by_d}");

    // a guard: the decision whose word is held by four blocks passes a limit of three posting
    // incidences; the other decision's two incidences pass, and keeps its rows
    let mut b = vec![
        doc("d-0000A", "alpha", "a1"),
        doc("d-0000B", "beta", "a2"),
        blk("s-0000B", "section", "d-0000B", "a1", ""),
        blk("c-00011", "claim", "s-0000B", "a1", "popular"),
        blk("c-00012", "claim", "s-0000B", "a2", "popular"),
        blk("c-00013", "claim", "s-0000B", "a3", "popular"),
        blk("c-00014", "claim", "s-0000B", "a4", "rare"),
    ];
    b.push(dec("D-0000D", "a1", "popular", "", &[]));
    b.push(dec("D-0000E", "a2", "rare", "", &[]));
    let (_e, r) = world(b);
    let st = r.read();
    let m = st.materialized(&view()).unwrap();
    let g = st.graph(&view()).unwrap();
    let w = st.vector_weights(WeightScope::Read(&view())).unwrap();
    let limits = SourceLimits {
        postings: 3,
        ..SourceLimits::FIXED
    };
    let advice = vector_neighbors_in(
        &m,
        &g,
        st.pack(),
        &w,
        &[id("D-0000D"), id("D-0000E")],
        AdviceCut::BRIEFING,
        &mut VectorBudget::briefing().with_source_limits(limits),
    );
    assert_eq!(advice.skipped, 1);
    assert_eq!(advice.rows.len(), 1);
    assert_eq!(advice.rows[0].source, id("D-0000E"));
    assert_eq!(advice.rows[0].block, id("c-00014"));
}

#[test]
fn r618_proposal_and_past_scopes_stay_without_decision_advice() {
    let (_d, mut r) = world(herons());
    land_with_a_tie(&mut r, VIEW);
    raw_commit(
        &mut r,
        "p",
        vec![dec("D-0000Y", "a8", "heron reed marsh", "", &[])],
    );
    let proposal = r
        .propose(&writer(), "p", "Add a decision", Some("Adds one."))
        .unwrap();
    let version = r.resolve_proposal(&proposal.id).unwrap().to_string();
    let st = r.read();
    let scope = st.resolve_scope(&format!("proposal:{version}")).unwrap();
    let b = st
        .brief(&scope, &cov(&["D-0000Y"]), Some(1_000_000))
        .unwrap();
    let v = serde_json::to_value(&b).unwrap();
    assert!(v.get("vector_neighbors").is_none(), "{v}");
    assert!(v.get("vector_neighbors_skipped").is_none(), "{v}");
    assert_eq!(
        st.vector_weights(WeightScope::Read(&scope))
            .unwrap()
            .stats(),
        Default::default()
    );
}

#[test]
fn r618_cli_and_mcp_show_the_same_decision_advice() {
    let s = Served::new();
    {
        let mut r = Rdy::open(s.dir.path()).unwrap();
        raw_commit(&mut r, "work", base());
        raw_commit(
            &mut r,
            "work",
            vec![dec("D-0000D", "a1", "zebra walrus", "", &[])],
        );
        land_with_a_tie(&mut r, "work");
        r.close().unwrap();
    }
    let mut c = McpClient::start_proxy(&s);
    let reply = c.call(
        "rdy_session",
        json!({"actor": "agent:r618", "run": "r1", "role": "writer"}),
    );
    assert!(reply.code().is_none());
    let m = c
        .call("rdy_brief", json!({"ids": ["D-0000D"], "scope": "canon"}))
        .ok();
    drop(c);
    let (ok, cli) = s.json(&["--json", "brief", "D-0000D"]);
    assert!(ok, "{cli}");
    assert_eq!(m["vector_neighbors"][0]["for"], "D-0000D", "{m}");
    assert_eq!(m["vector_neighbors"][0]["block"], "c-00002", "{m}");
    assert_eq!(m["vector_neighbors"], cli["vector_neighbors"]);
    assert_eq!(m["base"]["token"], cli["base"]["token"]);
    s.stop();
}

#[test]
fn r618_mcp_decide_and_write_receipts_agree() {
    // rdy_decide and rdy_write give a created decision the same advice rows
    let seed = |r: &mut Rdy| {
        raw_commit(r, VIEW, base());
        land_with_a_tie(r, VIEW);
    };
    let (dir, mut r) = project();
    seed(&mut r);
    r.close().unwrap();
    let mut c = McpClient::start(dir.path());
    let reply = c.call(
        "rdy_session",
        json!({"actor": "agent:r618", "run": "r2", "role": "writer"}),
    );
    assert!(reply.code().is_none());
    let t = c
        .call("rdy_brief", json!({"ids": ["s-0000B"], "scope": "canon"}))
        .ok()["base"]["token"]
        .as_str()
        .unwrap()
        .to_string();
    let d = c
        .call(
            "rdy_decide",
            json!({"brief": t, "parent": "s-0000B", "statement": "zebra walrus"}),
        )
        .ok();
    let rows = rows_of(&d);
    let created = d["created"].as_object().unwrap().values().next().unwrap();
    assert_eq!(rows.len(), 1, "decide receipt: {d:#}");
    assert_eq!(rows[0]["for"], *created, "{d:#}");
    assert_eq!(rows[0]["block"], "c-00002", "{d:#}");
}
