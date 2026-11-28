//! r6112 (D-067FH, D-CRTJG, D-X4GMH, D-KQ4CA): a blocking tension is a person's resolve card
//! only while it refuses a proposed landing. The queue reads the gate's own predicate: an open
//! blocking tension of a proposal's landing form, with at least one side a change of that
//! landing and every side canon, cited from a linked project or a change of that landing. A
//! cross-view tension stays blocking for its authors (tensions, propose, on_change) and gets its
//! card once a landing rekeys it to canon and it refuses the proposal that is left.
use rdy_engine::consequence::write_and_report;
use rdy_engine::engine::Local;
use rdy_engine::pending::{CARD_MAX_TOKENS, Item, ItemKind, Pending, PendingQuery};
use rdy_engine::tensions::*;
use rdy_engine::*;
use rdy_mcp::tools::{McpState, rdy_pending, rdy_session, rdy_tensions};
use rdy_model::{AnswerAct, BlockId, Hash, RepoId};
use rdy_qa::daemon::Served;
use rdy_qa::edit_loop::spec_doc;
use rdy_qa::fixtures::{approver, project, writer};
use rdy_qa::intake::{
    BATCH_SUMMARY, BATCH_TITLE, BATCH_VIEW, PERSON, TEST_SUMMARY, answer, assert_not_ready,
    batch_project, confirm_before_landing, decide_in, decision, put_answer,
};
use rdy_qa::tensions::{ag, change_of, cite, created, put, try_put, upd};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, OnceLock};

fn queue(r: &Rdy) -> Pending {
    r.read()
        .pending(&PendingQuery {
            person: PERSON.into(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .expect("pending")
}

/// The blocking resolve cards of `q`, each as (ref, its Involves fact), in queue order.
fn cards(q: &Pending) -> Vec<(String, String)> {
    q.items
        .iter()
        .filter(|i| i.blocking)
        .map(|i: &Item| {
            assert_eq!(i.kind, ItemKind::Resolve, "{i:#?}");
            let involves = i
                .facts
                .iter()
                .find(|f| f.name == "Involves")
                .map(|f| f.value.clone())
                .unwrap_or_default();
            (i.r#ref.clone(), involves)
        })
        .collect()
}

/// The blocking resolve cards of a queue in JSON (MCP or the command line), as [`cards`] gives.
fn json_cards(q: &Value) -> Vec<(String, String)> {
    q["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no items: {q}"))
        .iter()
        .filter(|i| i["blocking"] == json!(true))
        .map(|i| {
            let involves = i["facts"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|f| f["name"] == "Involves")
                .and_then(|f| f["value"].as_str())
                .unwrap_or_default()
                .to_string();
            (i["ref"].as_str().unwrap().to_string(), involves)
        })
        .collect()
}

/// The (label, severity) of each open premise shift a JSON tensions reply lists.
fn json_shifts(v: &Value) -> Vec<(String, String)> {
    v["tensions"]
        .as_array()
        .unwrap_or_else(|| panic!("no tensions: {v}"))
        .iter()
        .filter(|t| t["kind"] == "premise_shift")
        .map(|t| {
            (
                t["id"].as_str().unwrap().to_string(),
                t["severity"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn propose(r: &mut Rdy, view: &str) -> ProposalInfo {
    r.propose(&writer(), view, view, Some(TEST_SUMMARY))
        .unwrap_or_else(|e| panic!("propose {view}: {e}"))
}

fn approve(r: &mut Rdy, p: &ProposalInfo) -> Result<String, RdyError> {
    confirm_before_landing(r, &approver(), p);
    r.land(&approver(), &p.id)
}

/// Runs `f` with `r` as a local engine and an MCP session over it, then reopens the project.
fn over_mcp<T>(dir: &Path, r: Rdy, f: impl FnOnce(&Local, &mut McpState) -> T) -> (Rdy, T) {
    let e = Arc::new(Local::new(r));
    let mut st = McpState::new(Arc::clone(&e) as Arc<dyn rdy_engine::Engine>);
    rdy_session(
        &mut st,
        serde_json::from_value(json!({"actor": "agent:relay", "run": "r1", "role": "writer"}))
            .unwrap(),
    )
    .unwrap();
    let out = f(&e, &mut st);
    drop(st);
    Arc::try_unwrap(e)
        .ok()
        .expect("the engine has one owner")
        .close()
        .expect("close");
    (Rdy::open(dir).expect("reopen"), out)
}

fn mcp_pending(st: &mut McpState) -> Value {
    rdy_pending(
        st,
        serde_json::from_value(json!({"max_tokens": 20000})).unwrap(),
    )
    .expect("rdy_pending")
}

fn mcp_tensions(st: &mut McpState) -> Value {
    rdy_tensions(st, serde_json::from_value(json!({})).unwrap()).expect("rdy_tensions")
}

/// The shape of tgat1's shift between two views: view b cites A, view a edits A. The tension
/// blocks and both authors see it, but neither landing would put it into canon, so the queue
/// holds no card for it. Once a lands it rekeys to canon, refuses b, and b's card appears, over
/// the engine, MCP and the command line.
#[test]
fn r6112_cross_view_blocker_waits_until_it_blocks_a_landing() {
    let (dir, mut r) = project();
    let s = spec_doc(&mut r);
    let y = created(&put(&mut r, "b", cite(&s.section, &s.a)), "$y");
    // the write that opens the tension reports it to its author as blocking
    let (r, reply) = over_mcp(dir.path(), r, |e, _| {
        let a = s.a.clone();
        write_and_report(e, "a", None, move |r| {
            try_put(r, "a", upd(&a, "A changed."))
        })
        .expect("write a")
    });
    let mut r = r;
    let opened = reply["on_change"]["tensions"].as_array().unwrap();
    assert_eq!(opened.len(), 1, "{reply:#}");
    assert_eq!(
        (&opened[0]["kind"], &opened[0]["severity"]),
        (&json!("premise_shift"), &json!("blocking"))
    );
    let inflight = opened[0]["id"].as_str().unwrap().to_string();
    let pa = propose(&mut r, "a");
    let pb = propose(&mut r, "b");
    for p in [&pa, &pb] {
        assert_eq!(p.tensions.len(), 1, "{:?}", p.tensions);
        let t = &p.tensions[0];
        assert_eq!(
            (t.id.as_str(), t.kind, t.severity, t.refuses),
            (
                inflight.as_str(),
                TensionKind::PremiseShift,
                TensionSeverity::Blocking,
                Some(false)
            )
        );
    }
    // neither landing would put it into canon: no card in any surface
    assert_eq!(cards(&queue(&r)), vec![]);
    let (r, (q, tensions)) = over_mcp(dir.path(), r, |_, st| (mcp_pending(st), mcp_tensions(st)));
    let mut r = r;
    assert_eq!(json_cards(&q), vec![]);
    assert_eq!(
        json_shifts(&tensions),
        vec![(inflight.clone(), "blocking".to_string())]
    );

    // the first landing: the tension rekeys to canon and now refuses b's version
    approve(&mut r, &pa).unwrap();
    let rekeyed = rdy_qa::tensions::one(&r, TensionKind::PremiseShift);
    assert_ne!(tension_label(&rekeyed.id), inflight);
    assert_eq!(rekeyed.severity, TensionSeverity::Blocking);
    assert!(rdy_qa::tensions::has_canon(&rekeyed), "{rekeyed:#?}");
    assert!(rekeyed.involved.iter().any(|i| i.block == y));
    let label = tension_label(&rekeyed.id);
    assert_eq!(cards(&queue(&r)), vec![(label.clone(), pb.r#ref.clone())]);
    // the version b proposes now lists it as refusing, and its approval is refused
    let pb2 = propose(&mut r, "b");
    assert_eq!(pb2.tensions.len(), 1, "{:?}", pb2.tensions);
    assert_eq!(
        (pb2.tensions[0].id.as_str(), pb2.tensions[0].refuses),
        (label.as_str(), Some(true))
    );
    assert_eq!(cards(&queue(&r)), vec![(label.clone(), pb2.r#ref.clone())]);
    let e = approve(&mut r, &pb2).unwrap_err();
    assert_not_ready(&r, &e, &pb2.r#ref, &[E_BLOCKING_TENSION]);
    let (_r, (q, tensions)) = over_mcp(dir.path(), r, |_, st| (mcp_pending(st), mcp_tensions(st)));
    assert_eq!(json_cards(&q), vec![(label.clone(), pb2.r#ref.clone())]);
    assert_eq!(
        json_shifts(&tensions),
        vec![(label, "blocking".to_string())]
    );
}

/// The same shape over the command line's queue and tensions.
#[test]
fn r6112_cross_view_blocker_card_over_the_command_line() {
    let srv = Served::new();
    srv.stop();
    let mut r = Rdy::open(srv.dir.path()).unwrap();
    let s = spec_doc(&mut r);
    put(&mut r, "b", cite(&s.section, &s.a));
    put(&mut r, "a", upd(&s.a, "A changed."));
    let pa = propose(&mut r, "a");
    let pb = propose(&mut r, "b");
    let inflight = pb.tensions[0].id.clone();
    r.close().unwrap();
    let cli = |args: &[&str]| {
        let (ok, v) = srv.json(args);
        assert!(ok, "{args:?}: {v}");
        v
    };
    assert_eq!(json_cards(&cli(&["--json", "pending"])), vec![]);
    assert_eq!(
        json_shifts(&cli(&["--json", "tensions"])),
        vec![(inflight.clone(), "blocking".to_string())]
    );
    srv.stop();
    let mut r = Rdy::open(srv.dir.path()).unwrap();
    approve(&mut r, &pa).unwrap();
    let label = tension_label(&rdy_qa::tensions::one(&r, TensionKind::PremiseShift).id);
    r.close().unwrap();
    assert_eq!(
        json_cards(&cli(&["--json", "pending"])),
        vec![(label.clone(), pb.r#ref.clone())]
    );
    assert_eq!(
        json_shifts(&cli(&["--json", "tensions"])),
        vec![(label, "blocking".to_string())]
    );
}

/// A test detector of fork tensions with every kind of side. On the live write of `on` in the
/// in-flight scope (the landing's own change when a landing runs it) it reports one tension
/// with each second side: canon, a cited project, none (the change alone), another change
/// (`other`), an intent; in the canon scope one tension of canon blocks only. Each is
/// blocking, so only the sides decide.
struct EverySide {
    on: BlockId,
    canon: BlockId,
    other: OnceLock<(Hash, BlockId)>,
}

/// The summary of each tension [`EverySide`] reports, by its second side.
const CANON: &str = "with canon";
const FOREIGN: &str = "with a cited project";
const ALONE: &str = "the change alone";
const OTHER: &str = "with another change";
const INTENT: &str = "with an intent";
const ALL_CANON: &str = "canon only";

impl Detector for EverySide {
    fn kind(&self) -> TensionKind {
        TensionKind::Fork
    }
    fn own_severity(&self, _cx: &DetectCx<'_>, _f: &Found) -> Option<TensionSeverity> {
        Some(TensionSeverity::Blocking)
    }
    fn detect(
        &self,
        cx: &DetectCx<'_>,
        _seeds: Option<&BTreeSet<BlockId>>,
        out: &mut Vec<Found>,
    ) -> Result<(), RdyError> {
        let found = |summary: &str, involved: Vec<Involved>| Found {
            kind: TensionKind::Fork,
            involved,
            summary: summary.into(),
            stable: true,
        };
        let Some((cside, cv)) = cx.canon_side(&self.canon)? else {
            return Ok(());
        };
        let canon = cx.involved(cside, &self.canon, Some(cv))?;
        if cx.scope() == DetectScope::Canon {
            out.push(found(ALL_CANON, vec![canon]));
            return Ok(());
        }
        let Some(w) = cx.writes.live_on(&self.on).into_iter().next() else {
            return Ok(());
        };
        let mine = cx.of_write(&w);
        let side = |side: SideRef, block: &BlockId| Involved {
            side,
            block: block.clone(),
            version: None,
            content: None,
        };
        let foreign = side(
            SideRef::Foreign {
                repo: RepoId([7; 16]),
                entry: Hash::of(b"r6112 entry"),
            },
            &BlockId::parse("c-R6112").unwrap(),
        );
        let intent = side(
            SideRef::Intent {
                stable: Hash::of(b"r6112 intent"),
                version: Hash::of(b"r6112 intent v1"),
            },
            &self.canon,
        );
        out.push(found(CANON, vec![mine.clone(), canon]));
        out.push(found(FOREIGN, vec![mine.clone(), foreign]));
        out.push(found(ALONE, vec![mine.clone()]));
        if let Some((c, b)) = self.other.get() {
            out.push(found(
                OTHER,
                vec![mine.clone(), side(SideRef::Change(*c), b)],
            ));
        }
        out.push(found(INTENT, vec![mine, intent]));
        Ok(())
    }
}

/// The queue and the gate judge the sides alike: a side canon, cited from a linked project or
/// the landing's own change refuses and is a card; a side of another change or an intent is
/// neither; a tension of canon blocks only never refuses a landing and is no card.
#[test]
fn r6112_queue_and_gate_share_the_same_side_predicate() {
    let (_d, mut r) = project();
    let s = spec_doc(&mut r);
    let det: &'static EverySide = Box::leak(Box::new(EverySide {
        on: s.a.clone(),
        canon: s.c.clone(),
        other: OnceLock::new(),
    }));
    let other = change_of(&put(&mut r, "o", upd(&s.b, "B as o has it.")));
    det.other.set((other, s.b.clone())).unwrap();
    let dyn_det: &'static dyn Detector = det;
    r.set_detectors_for_tests(Box::leak(vec![dyn_det].into_boxed_slice()));
    put(&mut r, "m", upd(&s.a, "A as m has it."));
    // every kind of side stands open and blocking in the tension set
    let open = rdy_qa::tensions::open(&r);
    let mut summaries: Vec<&str> = open.iter().map(|t| t.summary.as_str()).collect();
    summaries.sort();
    let mut want = vec![ALL_CANON, ALONE, CANON, FOREIGN, INTENT, OTHER];
    want.sort();
    assert_eq!(summaries, want, "{open:#?}");
    assert!(open.iter().all(|t| t.severity == TensionSeverity::Blocking));
    let pm = propose(&mut r, "m");
    let refusing: BTreeSet<&str> = pm
        .tensions
        .iter()
        .filter(|t| t.refuses == Some(true))
        .map(|t| t.summary.as_str())
        .collect();
    assert_eq!(
        refusing,
        BTreeSet::from([CANON, FOREIGN, ALONE]),
        "{:#?}",
        pm.tensions
    );
    let refusing_ids: Vec<String> = {
        let mut ids: Vec<String> = pm
            .tensions
            .iter()
            .filter(|t| t.refuses == Some(true))
            .map(|t| t.id.clone())
            .collect();
        ids.sort();
        ids
    };
    // the queue holds a card for exactly the tensions that refuse, each involving the version
    let q = queue(&r);
    let got = cards(&q);
    assert_eq!(
        got.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        refusing_ids,
        "{:#?}",
        q.items
    );
    assert!(got.iter().all(|(_, v)| *v == pm.r#ref), "{got:?}");
    // and the approval is refused for them
    let e = approve(&mut r, &pm).unwrap_err();
    assert_not_ready(&r, &e, &pm.r#ref, &[E_BLOCKING_TENSION]);
    let issue = &e.issues[0];
    assert!(
        issue.message.contains("would put 3 blocking tension(s)"),
        "{issue:#?}"
    );
}

/// The queue keeps the eligibility it had: a rejected proposal's and a closed view's landing
/// blockers are no card, while the blocker of an open proposal is.
#[test]
fn r6112_rejected_and_closed_proposals_own_no_resolve_card() {
    let (dir, mut r, b) = batch_project();
    // the batch's decision rests on A; another view's edit of A lands first, so the batch's
    // landing would put a stale premise into canon
    decide_in(
        &mut r,
        BATCH_VIEW,
        DecisionInput {
            depends_on: vec![b.spec.a.to_string()],
            ..decision(&b.spec, "Guests rely on A", "Guests rely on A")
        },
    );
    put(&mut r, "other", upd(&b.spec.a, "A as other has it."));
    rdy_qa::fixtures::land(&mut r, "other").unwrap();
    let p = r
        .propose_subset(
            &ag(BATCH_VIEW),
            BATCH_VIEW,
            BATCH_TITLE,
            None,
            Some(BATCH_SUMMARY),
        )
        .unwrap();
    let refusing: Vec<String> = p
        .tensions
        .iter()
        .filter(|t| t.refuses == Some(true) && t.kind == TensionKind::PremiseShift)
        .map(|t| t.id.clone())
        .collect();
    assert_eq!(refusing.len(), 1, "{:#?}", p.tensions);
    let has_card = |r: &Rdy| {
        cards(&queue(r))
            .iter()
            .any(|(id, v)| *id == refusing[0] && *v == p.r#ref)
    };
    assert!(has_card(&r), "{:#?}", queue(&r).items);
    // closing the view withdraws the version: its card leaves the queue
    r.view_close(&ag(BATCH_VIEW), &[BATCH_VIEW.into()], "done")
        .unwrap();
    assert!(!has_card(&r), "{:#?}", queue(&r).items);
    assert_eq!(cards(&queue(&r)), vec![], "{:#?}", queue(&r).items);
    drop(dir);

    // a rejected proposal owns no card either
    let (dir, mut r, b) = batch_project();
    decide_in(
        &mut r,
        BATCH_VIEW,
        DecisionInput {
            depends_on: vec![b.spec.a.to_string()],
            ..decision(&b.spec, "Guests rely on A", "Guests rely on A")
        },
    );
    put(&mut r, "other", upd(&b.spec.a, "A as other has it."));
    rdy_qa::fixtures::land(&mut r, "other").unwrap();
    let p = r
        .propose_subset(
            &ag(BATCH_VIEW),
            BATCH_VIEW,
            BATCH_TITLE,
            None,
            Some(BATCH_SUMMARY),
        )
        .unwrap();
    assert!(
        cards(&queue(&r)).iter().any(|(_, v)| *v == p.r#ref),
        "{:#?}",
        queue(&r).items
    );
    let r = put_answer(
        dir.path(),
        r,
        &answer(&p.r#ref, AnswerAct::RejectProposal, "reject", "Reject"),
    );
    assert_eq!(cards(&queue(&r)), vec![], "{:#?}", queue(&r).items);
}
