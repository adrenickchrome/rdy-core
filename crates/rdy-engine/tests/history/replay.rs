//! ok7: replay. Selected changes become new changes in an owned open view, one per distinct
//! source, in dependency order, with one `Include` for the whole call. A replay brings no
//! unselected dependency, keeps each source base, and records a conflict wherever the target's
//! version differs from that base and from the replayed result. A result equal to the target's
//! version is already satisfied, and records none.
use crate::common;

use crate::redaction_fixture;

use rdy_engine::answer::AnswerRequest;
use rdy_engine::answer::relay::RelayInput;
use rdy_engine::check::api::{ReviewRequest, run_review};
use rdy_engine::pending::{CARD_MAX_TOKENS, ItemKind, PendingQuery};
use rdy_engine::plan::{PlanAnswerInput, PlanQuery, ProposePlanRequest};
use rdy_engine::tensions::TensionKind;
use rdy_engine::views::{ReplayResult, replay_order_for_tests};
use rdy_engine::*;
use rdy_model::plan::PlanAct;
use rdy_model::redaction::RedactTarget;
use rdy_model::*;
use rdy_store::closure::{END_OF_LOG, StoreSource, closure, write_batch};
use rdy_store::kinds;
use rdy_store::merge::{Side, conflict_id};
use rdy_store::segment::Location;
use rdy_store::stream_error::StreamError;
use rdy_store::sync_proof::ObjectSource;
use rdy_store::sync_stream::StreamHeader;
use rdy_store::take_batch::{TagChoice, UploadFacts, UploadTarget};
use rdy_store::view::ViewOpKind;
use redaction_fixture::{FixtureOptions, Proof, RequestSpec, authorized_batch_fixture};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;

const HUMAN: &str = "human:founder";

fn human() -> Session {
    Session::human(HUMAN.into(), Role::Writer).unwrap()
}

fn founder() -> Session {
    Session::human(HUMAN.into(), Role::Approver).unwrap()
}

fn agent(run: &str) -> Session {
    Session::agent("agent:a".into(), Some(run.into()), Role::Writer).unwrap()
}

fn write(r: &mut Rdy, s: &Session, view: &str, ops: Value) -> WriteResult {
    r.write(
        s,
        WriteRequest {
            view: view.into(),
            ops: serde_json::from_value(ops).unwrap(),
            justification: None,
            message: format!("write to {view}"),
        },
    )
    .unwrap_or_else(|e| panic!("write to {view}: {e}"))
}

fn land(r: &mut Rdy, view: &str) -> Hash {
    let p = r
        .propose(&human(), view, "ok7", Some(common::TEST_SUMMARY))
        .unwrap();
    common::confirm_exceptions(r, &founder(), &p);
    r.land(&founder(), &p.id).unwrap().parse().unwrap()
}

fn h(s: &str) -> Hash {
    s.parse().unwrap()
}

/// A landed canon: doc `one` holding prose x, y, z and w.
struct P {
    dir: tempfile::TempDir,
    r: Rdy,
    seed: Hash,
    one: String,
    x: String,
    y: String,
    z: String,
    w: String,
}

fn project() -> P {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let w = write(
        &mut r,
        &human(),
        "seed",
        json!([
            {"op": "create", "type": "folder", "id": "$f", "fields": {"name": "area"}},
            {"op": "create", "type": "doc", "id": "$one", "parent": "$f", "fields": {"name": "one", "title": "One", "doc_type": "page"}},
            {"op": "create", "type": "prose", "id": "$x", "parent": "$one", "body": "Text x."},
            {"op": "create", "type": "prose", "id": "$y", "parent": "$one", "body": "Text y."},
            {"op": "create", "type": "prose", "id": "$z", "parent": "$one", "body": "Text z."},
            {"op": "create", "type": "prose", "id": "$w", "parent": "$one", "body": "Text w."}
        ]),
    );
    land(&mut r, "seed");
    let id = |k: &str| w.created[k].clone();
    P {
        seed: h(&w.change),
        one: id("$one"),
        x: id("$x"),
        y: id("$y"),
        z: id("$z"),
        w: id("$w"),
        dir,
        r,
    }
}

fn update(r: &mut Rdy, s: &Session, view: &str, id: &str, body: &str) -> Hash {
    h(&write(
        r,
        s,
        view,
        json!([{"op": "update", "id": id, "body": body}]),
    )
    .change)
}

fn new_view(r: &mut Rdy, s: &Session, name: &str) {
    r.view_create(s, name, None, false).unwrap();
}

fn replay(r: &mut Rdy, s: &Session, view: &str, sources: &[Hash]) -> ReplayResult {
    let input: Vec<String> = sources.iter().map(|c| c.to_string()).collect();
    r.view_replay(s, view, &input)
        .unwrap_or_else(|e| panic!("replay into {view}: {e}"))
}

fn replay_err(r: &mut Rdy, s: &Session, view: &str, sources: &[String]) -> RdyError {
    r.view_replay(s, view, sources).unwrap_err()
}

fn change(r: &Rdy, c: &Hash) -> Change {
    r.read().reader().change(c).unwrap()
}

fn version(r: &Rdy, view: &str, id: &str) -> Option<Hash> {
    r.read()
        .materialized(&Scope::View(view.into()))
        .unwrap()
        .version_of(&BlockId::parse(id).unwrap())
}

fn canon_version(r: &Rdy, id: &str) -> Option<Hash> {
    r.read()
        .materialized(&Scope::Canon)
        .unwrap()
        .version_of(&BlockId::parse(id).unwrap())
}

fn included(r: &Rdy, view: &str) -> Vec<Hash> {
    r.read().included(view).as_ref().clone()
}

/// The new change replaying `source` in `res`.
fn new_of(res: &ReplayResult, source: &Hash) -> Hash {
    h(&res
        .replayed
        .iter()
        .find(|x| x.source == source.to_string())
        .unwrap_or_else(|| panic!("{source} was not replayed"))
        .change)
}

/// The log end and every ref: what a refused act must leave as it was.
fn log_state(r: &Rdy) -> (Location, Vec<(String, Vec<u8>)>) {
    (
        r.store().log_end(),
        r.read().reader().refs_with_prefix("").unwrap(),
    )
}

/// A conflict as (block, base, sorted sides of (change, version)).
type Shape = (
    String,
    Option<String>,
    Vec<(Option<String>, Option<String>)>,
);

fn shapes(cs: &[ConflictInfo]) -> BTreeMap<String, Shape> {
    cs.iter()
        .map(|c| {
            let mut sides: Vec<_> = c
                .sides
                .iter()
                .map(|s| (s.change.clone(), s.version.clone()))
                .collect();
            sides.sort();
            (c.block.clone(), (c.block.clone(), c.base.clone(), sides))
        })
        .collect()
}

fn shape(block: &str, base: Option<Hash>, sides: &[(Option<Hash>, Option<Hash>)]) -> Shape {
    let mut sides: Vec<_> = sides
        .iter()
        .map(|(c, v)| (c.map(|c| c.to_string()), v.map(|v| v.to_string())))
        .collect();
    sides.sort();
    (block.to_string(), base.map(|b| b.to_string()), sides)
}

/// The conflict id the existing recipe gives `c`.
fn recipe_id(c: &ConflictInfo) -> String {
    let mut sides: Vec<Side> = c
        .sides
        .iter()
        .map(|s| Side {
            change: s.change.as_deref().map(h),
            version: s.version.as_deref().map(h),
        })
        .collect();
    sides.sort();
    conflict_id(
        &BlockId::parse(&c.block).unwrap(),
        c.base.as_deref().map(h),
        &sides,
    )
    .to_string()
}

fn sorted(mut hs: Vec<Hash>) -> Vec<Hash> {
    hs.sort();
    hs
}

#[test]
fn ok7_replay_orders_sources_without_importing_deps() {
    let mut p = project();
    let r = &mut p.r;
    let c1 = update(r, &human(), "src", &p.x, "x one");
    let c2 = update(r, &human(), "src", &p.x, "x two");
    let c3 = update(r, &human(), "src", &p.y, "y one");
    assert!(change(r, &c2).deps.contains(&c1));
    let olds: BTreeSet<Hash> = [c1, c2, c3].into();
    // shuffled inputs with duplicates give one order: no edge outside the selection, so the
    // ready order is ascending hash
    let mut orders = vec![];
    for (n, input) in [vec![c3, c2, c2], vec![c2, c3, c3, c2]].iter().enumerate() {
        let view = format!("t{n}");
        new_view(r, &human(), &view);
        let res = replay(r, &human(), &view, input);
        let sources: Vec<Hash> = res.replayed.iter().map(|x| h(&x.source)).collect();
        assert_eq!(sources, sorted(vec![c2, c3]), "{view}");
        let news: Vec<String> = res.replayed.iter().map(|x| x.change.clone()).collect();
        assert_eq!(res.added, news);
        assert!(res.added_deps.is_empty() && res.removed.is_empty() && res.cascaded.is_empty());
        assert_eq!(res.changes, 2);
        // the unselected dependency is absent, and no source enters a dep list
        let inc = included(r, &view);
        assert!(!inc.contains(&c1), "{view}");
        assert_eq!(inc, news.iter().map(|c| h(c)).collect::<Vec<_>>());
        for c in &inc {
            let ch = change(r, c);
            assert!(ch.deps.iter().all(|d| !olds.contains(d)), "{view}: {ch:?}");
            assert!(olds.contains(&ch.links.replayed_from.unwrap()));
        }
        orders.push(sources);
    }
    assert_eq!(orders[0], orders[1]);
    // a selected chain replays in dependency order, whatever its hashes; the later replay
    // depends on the earlier one, never on its source
    new_view(r, &human(), "chain");
    let res = replay(r, &human(), "chain", &[c2, c1]);
    let sources: Vec<Hash> = res.replayed.iter().map(|x| h(&x.source)).collect();
    assert_eq!(sources, vec![c1, c2]);
    let (r1, r2) = (new_of(&res, &c1), new_of(&res, &c2));
    assert_eq!(change(r, &r2).deps, vec![r1]);
    // the chain applies on the target's own base: x reads as c2 wrote it
    assert_eq!(version(r, "chain", &p.x), version(r, "src", &p.x));
    assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
}

#[test]
fn ok7_excluding_one_independent_replay_keeps_the_other() {
    let mut p = project();
    let r = &mut p.r;
    let a = update(r, &human(), "src", &p.x, "x a");
    let b = update(r, &human(), "src", &p.y, "y b");
    for (n, gone) in [a, b].iter().enumerate() {
        let view = format!("t{n}");
        new_view(r, &human(), &view);
        let res = replay(r, &human(), &view, &[a, b]);
        let (ra, rb) = (new_of(&res, &a), new_of(&res, &b));
        // independent replays gain no dependency on each other
        assert!(!change(r, &rb).deps.contains(&ra));
        assert!(!change(r, &ra).deps.contains(&rb));
        let (out, kept) = if *gone == a { (ra, rb) } else { (rb, ra) };
        let ex = r
            .view_exclude(&human(), &view, &[out.to_string()], true)
            .unwrap();
        assert!(ex.cascaded.is_empty(), "{view}: {:?}", ex.cascaded);
        assert_eq!(included(r, &view), vec![kept], "{view}");
    }
    // a shared block and a selected source dependency still cascade
    let c = update(r, &human(), "src", &p.z, "z c");
    let d = update(r, &human(), "src", &p.z, "z d");
    new_view(r, &human(), "tc");
    let res = replay(r, &human(), "tc", &[d, c]);
    let (rc, rd) = (new_of(&res, &c), new_of(&res, &d));
    assert_eq!(change(r, &rd).deps, vec![rc]);
    let e = r
        .view_exclude(&human(), "tc", &[rc.to_string()], false)
        .unwrap_err();
    assert_eq!(e.code, E_HAS_DEPENDENTS);
    let ex = r
        .view_exclude(&human(), "tc", &[rc.to_string()], true)
        .unwrap();
    assert_eq!(ex.cascaded, vec![rd.to_string()]);
    assert!(included(r, "tc").is_empty());
}

#[test]
fn ok7_replay_copies_authored_fields_and_alternative() {
    let p = project();
    let P { dir, mut r, x, .. } = p;
    // a source with every authored field set, written by another actor in another view
    let xid = BlockId::parse(&x).unwrap();
    let base = r
        .read()
        .materialized(&Scope::Canon)
        .unwrap()
        .get(&xid)
        .unwrap()
        .clone();
    let mut edited = base.clone();
    edited.body = "x, as the source wrote it".into();
    let source = Change {
        view: "elsewhere".into(),
        ops: vec![Op::Update {
            base: base.version_hash(),
            block: edited,
        }],
        deps: vec![],
        provenance: Provenance {
            actor: "agent:source".into(),
            run: Some("run-src".into()),
            role: Role::Writer,
            at_ms: 42,
        },
        justification: Some(Justification::Editorial {
            class: EditorialClass::Clarify,
            reason: "say it plainly".into(),
        }),
        message: "the source's message".into(),
        links: ChangeLinks {
            intent: Some(Hash::of(b"the source session's intent")),
            alternative: Some(AltChoice {
                set: Hash::of(b"an alternative set"),
                member: "elsewhere".into(),
            }),
            client_nonce: Some("source retry nonce".into()),
            imported_by: Some(ActorRun {
                actor: "agent:importer".into(),
                run: None,
            }),
            replayed_from: None,
            briefing: Some(Hash::of(b"the briefing token")),
            ported_from: None,
        },
        read_identity: None,
    };
    let src = r
        .store_mut()
        .commit_to_view("elsewhere", source.clone())
        .unwrap();
    r.close().unwrap();
    let mut r = Rdy::open(dir.path()).unwrap();
    let source = change(&r, &src);
    // the caller: an agent in its own view
    let caller = agent("run-c");
    new_view(&mut r, &caller, "run-c");
    let pre = r.read().view_head("run-c").unwrap().head;
    let res = replay(&mut r, &caller, "run-c", &[src]);
    let new = new_of(&res, &src);
    let c = change(&r, &new);
    // copied exactly
    assert_eq!(c.ops, source.ops);
    assert_eq!(c.justification, source.justification);
    assert_eq!(c.message, source.message);
    assert_eq!(c.links.alternative, source.links.alternative);
    assert_eq!(c.links.briefing, source.links.briefing);
    // set for the new act
    assert_eq!(c.view, "run-c");
    assert_eq!(c.links.replayed_from, Some(src));
    assert_eq!(c.links.client_nonce, Some(format!("replay:{pre}:0")));
    assert_eq!(c.links.intent, None);
    assert_eq!(c.links.imported_by, None);
    // the caller's provenance, the same as the one Include's
    let include = r.read().reader().view_op(&h(&res.head)).unwrap();
    assert_eq!(include.op, ViewOpKind::Include { changes: vec![new] });
    assert_eq!(
        (c.provenance.actor.as_str(), c.provenance.run.as_deref()),
        ("agent:a", Some("run-c"))
    );
    assert_eq!(c.provenance.role, Role::Writer);
    assert_eq!(c.provenance.at_ms, include.at_ms);
    assert_eq!(
        (include.actor.as_str(), include.run.as_deref()),
        ("agent:a", Some("run-c"))
    );
    // the current encoding, and no source dependency: x applies on canon's base, so the change
    // depends on what an ordinary write in the view would (the landed producer of x)
    assert_eq!(
        c.stored_identity().unwrap().version,
        rdy_model::encoding::CHANGE_ENCODING
    );
    assert_eq!(c.deps, vec![p_seed(&r, &x)]);
    // a second replay of the same source is a distinct act through the changed head
    let res2 = replay(&mut r, &caller, "run-c", &[src]);
    let again = change(&r, &new_of(&res2, &src));
    assert_ne!(new_of(&res2, &src), new);
    assert_eq!(
        again.links.client_nonce,
        Some(format!("replay:{}:0", res.head))
    );
}

/// The landed change that produced canon's version of `id`.
fn p_seed(r: &Rdy, id: &str) -> Hash {
    let v = r
        .read()
        .materialized(&Scope::Canon)
        .unwrap()
        .version_of(&BlockId::parse(id).unwrap())
        .unwrap();
    r.read().reader().producer(&v).unwrap().unwrap()
}

#[test]
fn ok7_replay_divergence_records_every_op_case() {
    let mut p = project();
    let r = &mut p.r;
    // a landed create: the create-collision source
    let k = write(
        r,
        &human(),
        "kview",
        json!([{"op": "create", "type": "prose", "id": "$k", "parent": p.one, "body": "Text k."}]),
    );
    let s_new = h(&k.change);
    let kid = k.created["$k"].clone();
    land(r, "kview");
    let canon = canon_version;
    let (cx, cy, cz, cw, ck) = (
        canon(r, &p.x),
        canon(r, &p.y),
        canon(r, &p.z),
        canon(r, &p.w),
        canon(r, &kid),
    );
    // the sources, each on canon's base
    let s_upd = update(r, &human(), "src", &p.x, "x src");
    let s_del = h(&write(r, &human(), "src", json!([{"op": "delete", "id": p.y}])).change);
    let s_miss = update(r, &human(), "src", &p.z, "z src");
    let s_eq = update(r, &human(), "src", &p.w, "w same");
    // a replay of the landed creator into a view that still holds its version: the result is
    // the target's version, so no conflict
    new_view(r, &human(), "same");
    let res = replay(r, &human(), "same", &[s_new]);
    assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
    assert_eq!(version(r, "same", &kid), ck);
    // the target diverges on every block
    new_view(r, &human(), "t");
    let t_upd = update(r, &human(), "t", &p.x, "x t");
    let t_y = update(r, &human(), "t", &p.y, "y t");
    let t_miss = h(&write(r, &human(), "t", json!([{"op": "delete", "id": p.z}])).change);
    let t_eq = update(r, &human(), "t", &p.w, "w same");
    let t_k = update(r, &human(), "t", &kid, "k t");
    assert_eq!(version(r, "t", &p.w), version(r, "src", &p.w));
    let res = replay(r, &human(), "t", &[s_upd, s_del, s_miss, s_eq, s_new]);
    let rn = |s: &Hash| Some(new_of(&res, s));
    let src_v = |r: &Rdy, id: &str| version(r, "src", id);
    let want: BTreeMap<String, Shape> = [
        // an update on another base
        shape(
            &p.x,
            cx,
            &[
                (Some(t_upd), Some(change_version(r, &t_upd))),
                (rn(&s_upd), src_v(r, &p.x)),
            ],
        ),
        // a delete on another base: a null replay side
        shape(
            &p.y,
            cy,
            &[
                (Some(t_y), Some(change_version(r, &t_y))),
                (rn(&s_del), None),
            ],
        ),
        // an update of a block the target deleted: a null target side
        shape(
            &p.z,
            cz,
            &[(Some(t_miss), None), (rn(&s_miss), src_v(r, &p.z))],
        ),
        // a create of an id the target holds (at another version)
        shape(
            &kid,
            None,
            &[(Some(t_k), Some(change_version(r, &t_k))), (rn(&s_new), ck)],
        ),
    ]
    .into_iter()
    .map(|s| (s.0.clone(), s))
    .collect();
    assert_eq!(shapes(&res.conflicts), want);
    for c in &res.conflicts {
        assert_eq!(c.id, recipe_id(c), "{}", c.block);
    }
    // w: another base (canon's) but the result the target holds (t_eq's): no conflict, and w
    // keeps that version (ruling task-7-round1); x above is the same base with another result
    assert_ne!(cw, version(r, "t", &p.w));
    assert_eq!(version(r, "t", &p.w), src_v(r, &p.w));
    // the conflicts are the view's: a read agrees, and a conflicted block reads as its base
    let read = r.read().conflicts(&Scope::View("t".into())).unwrap();
    assert_eq!(read.len(), 4);
    assert_eq!(version(r, "t", &p.x), cx);
    // the target's own changes are untouched
    for c in [t_upd, t_y, t_miss, t_eq, t_k] {
        assert!(included(r, "t").contains(&c));
    }
}

/// The version the single op of change `c` writes.
fn change_version(r: &Rdy, c: &Hash) -> Hash {
    match &change(r, c).ops[..] {
        [Op::Update { block, .. }] | [Op::Create { block }] => block.version_hash(),
        ops => panic!("{ops:?}"),
    }
}

#[test]
fn ok7_replay_chain_does_not_resolve_target_conflicts() {
    let mut p = project();
    let r = &mut p.r;
    let cx = canon_version(r, &p.x);
    let cy = canon_version(r, &p.y);
    // a selected chain on x, and two independent sources on y
    let c1 = update(r, &human(), "src", &p.x, "x one");
    let c2 = update(r, &human(), "src", &p.x, "x two");
    let a = update(r, &human(), "sa", &p.y, "y a");
    let b = update(r, &human(), "sb", &p.y, "y b");
    // the target diverges on x and already holds a conflict on y
    new_view(r, &human(), "t");
    let t_x = update(r, &human(), "t", &p.x, "x t");
    let v1 = update(r, &human(), "v1", &p.y, "y v1");
    let v2 = update(r, &human(), "v2", &p.y, "y v2");
    r.view_include(&human(), "t", &[v1.to_string(), v2.to_string()])
        .unwrap();
    assert_eq!(
        r.read().conflicts(&Scope::View("t".into())).unwrap().len(),
        1
    );
    let res = replay(r, &human(), "t", &[c2, b, c1, a]);
    let (r1, r2, ra, rb) = (
        new_of(&res, &c1),
        new_of(&res, &c2),
        new_of(&res, &a),
        new_of(&res, &b),
    );
    // each replay on y depends on the latest earlier one there, never on the target's sides
    let (first, second) = if res.replayed.iter().position(|x| h(&x.change) == ra)
        < res.replayed.iter().position(|x| h(&x.change) == rb)
    {
        (ra, rb)
    } else {
        (rb, ra)
    };
    assert_eq!(change(r, &second).deps, vec![first]);
    assert!(change(r, &first).deps.is_empty());
    assert_eq!(change(r, &r2).deps, vec![r1]);
    // every side stays: the target's and each replay's
    let got = shapes(&res.conflicts);
    let xv = |c: &Hash| Some(change_version(r, c));
    assert_eq!(
        got[&p.x],
        shape(
            &p.x,
            cx,
            &[
                (Some(t_x), xv(&t_x)),
                (Some(r1), xv(&r1)),
                (Some(r2), xv(&r2))
            ]
        )
    );
    assert_eq!(
        got[&p.y],
        shape(
            &p.y,
            cy,
            &[
                (Some(v1), xv(&v1)),
                (Some(v2), xv(&v2)),
                (Some(ra), xv(&ra)),
                (Some(rb), xv(&rb))
            ]
        )
    );
    // an explicit write that covers every side resolves each, one block at a time
    let resolve = |r: &mut Rdy, id: &str, base: Option<Hash>, body: &str| {
        write(
            r,
            &human(),
            "t",
            json!([{"op": "update", "id": id, "base": base.unwrap().to_string(), "body": body}]),
        )
    };
    resolve(r, &p.x, cx, "x resolved");
    let left = r.read().conflicts(&Scope::View("t".into())).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].block.to_string(), p.y);
    resolve(r, &p.y, cy, "y resolved");
    assert!(
        r.read()
            .conflicts(&Scope::View("t".into()))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn ok7_replay_missing_parent_is_atomic() {
    let mut p = project();
    let r = &mut p.r;
    // a doc only view src has, then a source that writes x and puts a prose under that doc
    let s0 = write(
        r,
        &human(),
        "src",
        json!([{"op": "create", "type": "doc", "id": "$d", "fields": {"name": "three", "title": "Three", "doc_type": "page"}}]),
    );
    let three = s0.created["$d"].clone();
    let s1 = update(r, &human(), "src", &p.x, "x one");
    let s2 = h(&write(
        r,
        &human(),
        "src",
        json!([
            {"op": "update", "id": p.x, "body": "x two"},
            {"op": "create", "type": "prose", "id": "$n", "parent": three, "body": "Under three."}
        ]),
    )
    .change);
    assert!(change(r, &s2).deps.contains(&s1));
    new_view(r, &human(), "t");
    update(r, &human(), "t", &p.y, "y t");
    let before = log_state(r);
    let inc = included(r, "t");
    let head = r.read().view_head("t").unwrap().clone();
    let e = replay_err(r, &human(), "t", &[s1.to_string(), s2.to_string()]);
    assert_eq!(e.code, E_DEPS_MISSING);
    assert_eq!(
        e.message,
        format!("replay needs parent {three} in view \"t\"")
    );
    assert_eq!(
        e.fix,
        "create the parent in the target view, then replay again"
    );
    assert_eq!(log_state(r), before);
    assert_eq!(included(r, "t"), inc);
    assert_eq!(r.read().view_head("t").unwrap(), &head);
    // a parent on a conflict side does not count: one source diverges on doc one and puts a
    // prose under it
    update_fields(r, "t", &p.one, "One, in t");
    let s3 = h(&write(
        r,
        &human(),
        "src2",
        json!([
            {"op": "update", "id": p.one, "fields": {"title": "One, in src2"}},
            {"op": "create", "type": "prose", "id": "$m", "parent": p.one, "body": "Under one."}
        ]),
    )
    .change);
    let before = log_state(r);
    let e = replay_err(r, &human(), "t", &[s3.to_string()]);
    assert_eq!(e.code, E_DEPS_MISSING);
    assert_eq!(
        e.message,
        format!("replay needs parent {} in view \"t\"", p.one)
    );
    assert_eq!(log_state(r), before);
    // with the parent in the target, the same replay goes through
    r.view_include(&human(), "t", std::slice::from_ref(&s0.change))
        .unwrap();
    let res = replay(r, &human(), "t", &[s1, s2]);
    assert_eq!(res.replayed.len(), 2);
}

#[test]
fn ok7_replay_parent_created_by_the_same_call() {
    // ruling task-7 item 1: one write creates doc d, the next puts a prose under it, and the
    // second does not depend on the first. A replay of both succeeds whichever sorts first by
    // hash: the parent rule reads the whole call, as include's does
    let mut p = project();
    let r = &mut p.r;
    let mut orders = BTreeSet::new();
    for n in 0..64 {
        if orders.len() == 2 {
            break;
        }
        let src = format!("src{n}");
        let d = write(
            r,
            &human(),
            &src,
            json!([{"op": "create", "type": "doc", "id": "$d", "fields": {"name": format!("d{n}"), "title": "D", "doc_type": "page"}}]),
        );
        let did = d.created["$d"].clone();
        let w1 = h(&d.change);
        let c = write(
            r,
            &human(),
            &src,
            json!([{"op": "create", "type": "prose", "id": "$n", "parent": did, "body": format!("Under d, {n}.")}]),
        );
        let w2 = h(&c.change);
        assert!(!change(r, &w2).deps.contains(&w1));
        let t = format!("t{n}");
        new_view(r, &human(), &t);
        let res = replay(r, &human(), &t, &[w1, w2]);
        assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
        let prose = r
            .read()
            .block(
                &Scope::View(t.clone()),
                &BlockId::parse(&c.created["$n"]).unwrap(),
            )
            .unwrap();
        assert_eq!(prose.parent, Some(BlockId::parse(&did).unwrap()));
        orders.insert(w2 < w1);
        // a parent that an unselected change creates is still refused, with the exact text
        let u = format!("u{n}");
        new_view(r, &human(), &u);
        let before = log_state(r);
        let e = replay_err(r, &human(), &u, &[w2.to_string()]);
        assert_eq!(e.code, E_DEPS_MISSING);
        assert_eq!(
            e.message,
            format!("replay needs parent {did} in view \"{u}\"")
        );
        assert_eq!(
            e.fix,
            "create the parent in the target view, then replay again"
        );
        assert_eq!(log_state(r), before);
    }
    // both hash orders ran
    assert_eq!(orders.len(), 2);
}

/// A replayed child depends on the replay that supplies its parent in the same call, whichever
/// source sorts first by hash: excluding the parent's replay alone is `E_HAS_DEPENDENTS`, and
/// including the child elsewhere brings the parent's replay with it, so neither leaves an orphan.
#[test]
fn ok7_a_replayed_child_depends_on_the_replay_of_its_parent() {
    let mut p = project();
    let r = &mut p.r;
    let mut orders = BTreeSet::new();
    for n in 0..64 {
        if orders.len() == 2 {
            break;
        }
        let src = format!("src{n}");
        let d = write(
            r,
            &human(),
            &src,
            json!([{"op": "create", "type": "doc", "id": "$d", "fields": {"name": format!("d{n}"), "title": "D", "doc_type": "page"}}]),
        );
        let did = d.created["$d"].clone();
        let w1 = h(&d.change);
        let c = write(
            r,
            &human(),
            &src,
            json!([{"op": "create", "type": "prose", "id": "$n", "parent": did, "body": format!("Under d, {n}.")}]),
        );
        let w2 = h(&c.change);
        assert!(!change(r, &w2).deps.contains(&w1));
        let t = format!("t{n}");
        new_view(r, &human(), &t);
        let res = replay(r, &human(), &t, &[w2, w1]);
        let (r1, r2) = (new_of(&res, &w1), new_of(&res, &w2));
        assert!(change(r, &r2).deps.contains(&r1), "{n}");
        // the parent's replay is first, so the call stays one acyclic write
        let sources: Vec<Hash> = res.replayed.iter().map(|x| h(&x.source)).collect();
        assert_eq!(sources, vec![w1, w2]);
        // excluding the parent's replay alone is refused; nothing changes
        let before = log_state(r);
        let e = r
            .view_exclude(&human(), &t, &[r1.to_string()], false)
            .unwrap_err();
        assert_eq!(e.code, E_HAS_DEPENDENTS, "{e}");
        assert_eq!(log_state(r), before);
        // including the child elsewhere brings its parent's replay
        let u = format!("u{n}");
        new_view(r, &human(), &u);
        r.view_include(&human(), &u, &[r2.to_string()]).unwrap();
        assert!(included(r, &u).contains(&r1));
        r.propose(&human(), &u, "ok7", Some(common::TEST_SUMMARY))
            .unwrap_or_else(|e| panic!("propose {u}: {e}"));
        orders.insert(w2 < w1);
    }
    // both hash orders ran
    assert_eq!(orders.len(), 2);
}

#[test]
fn ok7_replay_and_its_source_never_conflict() {
    // ruling task-7 item 2, as ruling task-7-round1 restates it: source S updates x (u to v) in
    // view a and is replayed into b as R. S and R reach one result, so no later merge records a
    // conflict between them
    let mut p = project();
    let r = &mut p.r;
    let s = update(r, &human(), "a", &p.x, "x in a");
    new_view(r, &human(), "b");
    new_view(r, &human(), "c");
    let inflight = |r: &Rdy| r.read().conflicts(&Scope::Inflight).unwrap().len();
    assert_eq!(inflight(r), 0);
    let res = replay(r, &human(), "b", &[s]);
    assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
    let res = replay(r, &human(), "c", &[s]);
    assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
    // (1) the in-flight scope merges S and both replays: no conflict
    assert_eq!(inflight(r), 0);
    // (2) an include of S into c beside its replay: no conflict on x
    r.view_include(&human(), "c", &[s.to_string()]).unwrap();
    let conflicts = |r: &Rdy, v: &str| r.read().conflicts(&Scope::View(v.into())).unwrap().len();
    assert_eq!(conflicts(r, "c"), 0);
    assert_eq!(version(r, "c", &p.x), version(r, "a", &p.x));
    // (3) after view a lands, b and c hold no conflict on x, and b can land
    update(r, &human(), "b", &p.y, "y in b");
    land(r, "a");
    assert_eq!(conflicts(r, "b"), 0);
    assert_eq!(conflicts(r, "c"), 0);
    assert_eq!(inflight(r), 0);
    land(r, "b");
    assert_eq!(canon_version(r, &p.x), version(r, "c", &p.x));
    assert_eq!(canon_version(r, &p.y), version(r, "b", &p.y));
    // a landed doc and, unlanded, a prose under it, replayed into a view that holds the doc:
    // the doc's create reaches the version the view holds and agrees, so the prose finds its
    // parent there
    let d = write(
        r,
        &human(),
        "a3",
        json!([{"op": "create", "type": "doc", "id": "$d", "fields": {"name": "three", "title": "Three", "doc_type": "page"}}]),
    );
    let did = d.created["$d"].clone();
    land(r, "a3");
    let n = write(
        r,
        &human(),
        "a4",
        json!([{"op": "create", "type": "prose", "id": "$n", "parent": did, "body": "Under three."}]),
    );
    new_view(r, &human(), "b3");
    let res = replay(r, &human(), "b3", &[h(&d.change), h(&n.change)]);
    assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
    assert_eq!(
        r.read()
            .block(
                &Scope::View("b3".into()),
                &BlockId::parse(&n.created["$n"]).unwrap()
            )
            .unwrap()
            .parent,
        Some(BlockId::parse(&did).unwrap())
    );
    // a landed delete, replayed into a view whose base no longer holds the block: it agrees
    let del = h(&write(r, &human(), "a5", json!([{"op": "delete", "id": p.y}])).change);
    land(r, "a5");
    new_view(r, &human(), "b5");
    let res = replay(r, &human(), "b5", &[del]);
    assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
    assert_eq!(version(r, "b5", &p.y), None);
    // and the other way round: the replay lands first, then its source's view lands
    let s2 = update(r, &human(), "a2", &p.z, "z in a2");
    new_view(r, &human(), "b2");
    let res = replay(r, &human(), "b2", &[s2]);
    assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
    land(r, "b2");
    assert_eq!(conflicts(r, "a2"), 0);
    update(r, &human(), "a2", &p.w, "w in a2");
    land(r, "a2");
    assert_eq!(canon_version(r, &p.z), version(r, "a2", &p.z));
}

#[test]
fn ok7_two_replays_of_one_source_agree_after_one_lands() {
    // ruling task-7-round1, case a: S updates x in view a and is replayed into b (as r1) and
    // into c (as r2). b lands before S does, so canon's x is r1's. c then holds r2 against r1:
    // one result, so no conflict, and c lands
    let mut p = project();
    let r = &mut p.r;
    let s = update(r, &human(), "a", &p.x, "x in a");
    new_view(r, &human(), "b");
    new_view(r, &human(), "c");
    assert!(replay(r, &human(), "b", &[s]).conflicts.is_empty());
    assert!(replay(r, &human(), "c", &[s]).conflicts.is_empty());
    update(r, &human(), "c", &p.y, "y in c");
    let conflicts = |r: &Rdy, v: &str| r.read().conflicts(&Scope::View(v.into())).unwrap().len();
    let inflight = |r: &Rdy| r.read().conflicts(&Scope::Inflight).unwrap().len();
    land(r, "b");
    assert_eq!(canon_version(r, &p.x), version(r, "a", &p.x));
    assert_eq!(conflicts(r, "c"), 0);
    assert_eq!(conflicts(r, "a"), 0);
    assert_eq!(inflight(r), 0);
    land(r, "c");
    assert_eq!(canon_version(r, &p.x), version(r, "a", &p.x));
    assert_eq!(canon_version(r, &p.y), version(r, "c", &p.y));
    // and S's own view still lands after both
    update(r, &human(), "a", &p.z, "z in a");
    assert_eq!(conflicts(r, "a"), 0);
    land(r, "a");
    assert_eq!(canon_version(r, &p.z), version(r, "a", &p.z));
}

#[test]
fn ok7_source_view_lands_later_work_after_its_replay_lands() {
    // D-NME32: S is replayed into b, and b lands, so S reads landed at b's landing. View a keeps
    // S; its later work lands without S, and S is not landed a second time
    let mut p = project();
    let r = &mut p.r;
    let s = update(r, &human(), "a", &p.x, "x in a");
    new_view(r, &human(), "b");
    let rs = new_of(&replay(r, &human(), "b", &[s]), &s);
    let lb = land(r, "b");
    assert_eq!(r.store().landing_of(&s).unwrap(), Some(lb));
    assert_eq!(r.store().landing_of(&rs).unwrap(), Some(lb));
    assert!(included(r, "a").contains(&s), "the view keeps the source");
    let z = update(r, &human(), "a", &p.z, "z in a");
    let prop = r
        .propose(&human(), "a", "ok7", Some(common::TEST_SUMMARY))
        .unwrap();
    let carried = r.read().reader().proposal(&h(&prop.id)).unwrap().changes;
    assert_eq!(carried, vec![z], "the proposal carries only the later work");
    common::confirm_exceptions(r, &founder(), &prop);
    let la: Hash = r.land(&founder(), &prop.id).unwrap().parse().unwrap();
    assert_ne!(la, lb);
    assert_eq!(r.store().landing_of(&z).unwrap(), Some(la));
    assert_eq!(
        r.store().landing_of(&s).unwrap(),
        Some(lb),
        "S keeps its one landing"
    );
    assert_eq!(canon_version(r, &p.z), version(r, "a", &p.z));
    assert_eq!(canon_version(r, &p.x), version(r, "a", &p.x));
}

/// The chain rules of a holder over canon's whole chain.
fn canon_chain_rules(r: &Rdy) -> Result<(), rdy_store::StoreError> {
    let reader = r.store().reader();
    let head = reader.canon_head().unwrap().unwrap();
    let chain: Vec<_> = reader
        .tag_chain(&head)?
        .into_iter()
        .map(|(h, l)| (h, std::sync::Arc::new(l)))
        .collect();
    rdy_store::check_holder::chain_rules("canon", &chain, &mut |_, c| {
        reader.change(c).map(|c| Some(std::sync::Arc::new(c)))
    })
}

/// Runs `run` with varied texts until it has seen both hash orders of the source and its replay,
/// and both of the source and the next write (the two the merge of the view orders by id when no
/// dep does). `run` returns (source < replay, source < next).
fn all_orders(mut run: impl FnMut(usize) -> (bool, bool)) {
    let (mut replays, mut nexts) = (BTreeSet::new(), BTreeSet::new());
    for n in 0..64 {
        let (a, b) = run(n);
        replays.insert(a);
        nexts.insert(b);
        if replays.len() == 2 && nexts.len() == 2 {
            return;
        }
    }
    panic!("64 tries never saw both hash orders: source/replay {replays:?}, source/next {nexts:?}");
}

fn view_conflicts(r: &Rdy, view: &str) -> Vec<rdy_store::merge::Conflict> {
    r.read()
        .conflicts(&Scope::View(view.into()))
        .unwrap()
        .to_vec()
}

/// View `view` has no conflict, live or merged from scratch, and reads `id` as `want`.
fn assert_clean(r: &Rdy, view: &str, id: &str, want: Option<Hash>, order: &str) {
    assert_eq!(view_conflicts(r, view), [], "{order}");
    let merged = r.store().reader().view_merge(view).unwrap();
    assert_eq!(merged.conflicts, [], "from scratch: {order}");
    assert_eq!(version(r, view, id), want, "{order}");
}

/// The conflict count `view ls` gives view `view`.
fn listed_conflicts(r: &Rdy, view: &str) -> usize {
    let rows = r.read().view_list(false, 30, 0).unwrap();
    rows.iter().find(|v| v.name == view).unwrap().conflicts
}

/// Closes and opens the project: every scope is then built from scratch.
fn reopen(p: P) -> P {
    let P {
        dir,
        r,
        seed,
        one,
        x,
        y,
        z,
        w,
    } = p;
    r.close().unwrap();
    let r = Rdy::open(dir.path()).unwrap();
    P {
        dir,
        r,
        seed,
        one,
        x,
        y,
        z,
        w,
    }
}

/// Lands view `a`: the chain rules hold and canon reads `id` as `want`.
fn land_a(r: &mut Rdy, id: &str, want: Option<Hash>, order: &str) {
    land(r, "a");
    canon_chain_rules(r).unwrap_or_else(|e| panic!("{order}: {e}"));
    assert_eq!(canon_version(r, id), want, "{order}");
}

/// View `a` deletes y (the source), and view `b` replays it and lands.
fn y_deleted_and_landed(n: usize) -> (P, Hash, Hash) {
    let mut p = project();
    let r = &mut p.r;
    // the delete has no text of its own: its message varies its hash
    let source = h(&r
        .write(
            &human(),
            WriteRequest {
                view: "a".into(),
                ops: serde_json::from_value(json!([{"op": "delete", "id": p.y}])).unwrap(),
                justification: None,
                message: format!("delete {n}"),
            },
        )
        .unwrap()
        .change);
    new_view(r, &human(), "b");
    let replayed = new_of(&replay(r, &human(), "b", &[source]), &source);
    land(r, "b");
    (p, source, replayed)
}

/// Creates y again in view `a`.
fn create_y(r: &mut Rdy, one: &str, y: &str, n: usize) -> Hash {
    h(&write(
        r,
        &human(),
        "a",
        json!([{"op": "create", "type": "prose", "id": y, "parent": one, "body": format!("back {n}")}]),
    )
    .change)
}

/// View `a` updates x (the source), and view `b` replays it and lands. `pin` pins `a`.
fn x_replayed_and_landed(n: usize, pin: bool) -> (P, Hash, Hash) {
    let mut p = project();
    let r = &mut p.r;
    if pin {
        r.view_create(&human(), "a", None, true).unwrap();
    }
    let source = update(r, &human(), "a", &p.x, &format!("x in a {n}"));
    new_view(r, &human(), "b");
    let replayed = new_of(&replay(r, &human(), "b", &[source]), &source);
    land(r, "b");
    (p, source, replayed)
}

#[test]
fn fac1339_t1_the_source_views_next_write_depends_on_the_replay() {
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let r = &mut p.r;
        let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        let order = format!("source {source}, replay {replayed}, next {next}");
        assert_eq!(change(r, &next).deps, [replayed], "{order}");
        let want = Some(change_version(r, &next));
        assert_clean(r, "a", &p.x, want, &order);
        land_a(r, &p.x, want, &order);
        (source < replayed, source < next)
    });
}

#[test]
fn fac1339_t2_a_re_create_depends_on_the_replayed_delete() {
    all_orders(|n| {
        let (mut p, source, replayed) = y_deleted_and_landed(n);
        let r = &mut p.r;
        let next = create_y(r, &p.one, &p.y, n);
        let order = format!("source {source}, replay {replayed}, next {next}");
        assert_eq!(change(r, &next).deps, [replayed], "{order}");
        let want = Some(change_version(r, &next));
        assert_clean(r, "a", &p.y, want, &order);
        land_a(r, &p.y, want, &order);
        (source < replayed, source < next)
    });
}

#[test]
fn fac1339_t3_a_third_write_depends_on_the_second() {
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let r = &mut p.r;
        let second = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        let third = update(r, &human(), "a", &p.x, &format!("x a third time {n}"));
        let order = format!("source {source}, replay {replayed}, second {second}, third {third}");
        assert_eq!(change(r, &third).deps, [second], "{order}");
        let want = Some(change_version(r, &third));
        assert_clean(r, "a", &p.x, want, &order);
        let la = land(r, "a");
        assert_eq!(r.store().landing_of(&second).unwrap(), Some(la), "{order}");
        assert_eq!(r.store().landing_of(&third).unwrap(), Some(la), "{order}");
        canon_chain_rules(r).unwrap_or_else(|e| panic!("{order}: {e}"));
        assert_eq!(canon_version(r, &p.x), want, "{order}");
        (source < replayed, source < second)
    });
}

/// A pinned view's base does not hold the replay's landing: the view still reads the block from
/// its source, so the next write depends on the source.
#[test]
fn fac1339_t4_a_pinned_views_next_write_still_depends_on_its_source() {
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, true);
        let r = &mut p.r;
        let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        let order = format!("source {source}, replay {replayed}, next {next}");
        assert_eq!(change(r, &next).deps, [source], "{order}");
        // a merge from scratch, as a reopened store reads the view
        let merged = r.store().reader().view_merge("a").unwrap();
        assert_eq!(merged.conflicts, [], "{order}");
        assert_eq!(
            version(r, "a", &p.x),
            Some(change_version(r, &next)),
            "{order}"
        );
        (source < replayed, source < next)
    });
}

#[test]
fn fac1339_t5_before_the_replay_lands_the_next_write_depends_on_the_source() {
    all_orders(|n| {
        let mut p = project();
        let r = &mut p.r;
        let source = update(r, &human(), "a", &p.x, &format!("x in a {n}"));
        new_view(r, &human(), "b");
        let replayed = new_of(&replay(r, &human(), "b", &[source]), &source);
        let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        assert_eq!(change(r, &next).deps, [source]);
        (source < replayed, source < next)
    });
}

#[test]
fn fac1339_t6_a_reopened_source_view_reads_clean_and_lands() {
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let next = update(&mut p.r, &human(), "a", &p.x, &format!("x again {n}"));
        let mut p = reopen(p);
        let r = &mut p.r;
        let order = format!("update: source {source}, replay {replayed}, next {next}");
        let want = Some(change_version(r, &next));
        // the list counts the conflicts before any read builds the view
        assert_eq!(listed_conflicts(r, "a"), 0, "{order}");
        assert_clean(r, "a", &p.x, want, &order);
        assert_eq!(r.read().conflicts(&Scope::Inflight).unwrap().len(), 0);
        land_a(r, &p.x, want, &order);
        (source < replayed, source < next)
    });
    all_orders(|n| {
        let (mut p, source, replayed) = y_deleted_and_landed(n);
        let next = create_y(&mut p.r, &p.one, &p.y, n);
        let mut p = reopen(p);
        let r = &mut p.r;
        let order = format!("re-create: source {source}, replay {replayed}, next {next}");
        let want = Some(change_version(r, &next));
        // the list counts the conflicts before any read builds the view
        assert_eq!(listed_conflicts(r, "a"), 0, "{order}");
        assert_clean(r, "a", &p.y, want, &order);
        assert_eq!(r.read().conflicts(&Scope::Inflight).unwrap().len(), 0);
        land_a(r, &p.y, want, &order);
        (source < replayed, source < next)
    });
}

/// The conflicts the last `Rebase` op of view `view` recorded.
fn rebase_recorded(r: &Rdy, view: &str) -> Vec<rdy_store::merge::Conflict> {
    let st = r.read();
    let head = st.view_head(view).unwrap().head;
    match st.reader().view_op(&head).unwrap().op {
        ViewOpKind::Rebase { conflicts, .. } => conflicts,
        op => panic!("{op:?}"),
    }
}

#[test]
fn fac1339_t7_the_source_view_rebases_over_a_later_landing() {
    // another block moves canon
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let r = &mut p.r;
        let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        update(r, &human(), "k", &p.y, "y in k");
        land(r, "k");
        let order = format!("other block: source {source}, replay {replayed}, next {next}");
        assert_eq!(rebase_recorded(r, "a"), [], "{order}");
        let want = Some(change_version(r, &next));
        assert_clean(r, "a", &p.x, want, &order);
        land_a(r, &p.x, want, &order);
        (source < replayed, source < next)
    });
    // the later landing writes x and the view has not written x since: it reads canon's
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let r = &mut p.r;
        let canon = update(r, &human(), "k", &p.x, &format!("x in k {n}"));
        land(r, "k");
        let order = format!("unwritten: source {source}, replay {replayed}, k {canon}");
        assert_eq!(rebase_recorded(r, "a"), [], "{order}");
        let want = Some(change_version(r, &canon));
        assert_clean(r, "a", &p.x, want, &order);
        (source < replayed, source < canon)
    });
    // the later landing writes x itself: one conflict, which a write resolves
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let r = &mut p.r;
        let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        let canon = update(r, &human(), "k", &p.x, &format!("x in k {n}"));
        land(r, "k");
        let order = format!("x: source {source}, replay {replayed}, next {next}");
        let conflicts = view_conflicts(r, "a");
        assert_eq!(conflicts.len(), 1, "{order}");
        let sides: BTreeSet<Option<Hash>> = conflicts[0].sides.iter().map(|s| s.change).collect();
        assert_eq!(sides, [Some(canon), Some(next)].into(), "{order}");
        // the landing recorded what a merge from scratch reads
        assert_eq!(rebase_recorded(r, "a"), conflicts, "{order}");
        let merged = r.store().reader().view_merge("a").unwrap();
        assert_eq!(merged.conflicts, conflicts, "{order}");
        let base = conflicts[0].base.unwrap().to_string();
        let fix = write(
            r,
            &human(),
            "a",
            json!([{"op": "update", "id": p.x, "base": base, "body": format!("x resolved {n}")}]),
        );
        let want = Some(change_version(r, &h(&fix.change)));
        assert_clean(r, "a", &p.x, want, &order);
        land_a(r, &p.x, want, &order);
        (source < replayed, source < next)
    });
    // the replay lands after the next write, which still names the source: the rebase at that
    // landing records no conflict
    all_orders(|n| {
        let mut p = project();
        let r = &mut p.r;
        let source = update(r, &human(), "a", &p.x, &format!("x in a {n}"));
        new_view(r, &human(), "b");
        let replayed = new_of(&replay(r, &human(), "b", &[source]), &source);
        let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        land(r, "b");
        let order = format!("same landing: source {source}, next {next}");
        assert_eq!(rebase_recorded(r, "a"), [], "{order}");
        assert_clean(r, "a", &p.x, Some(change_version(r, &next)), &order);
        (source < replayed, source < next)
    });
}

#[test]
fn fac1339_t8_a_view_that_includes_the_next_write_reads_clean() {
    for with_source in [false, true] {
        all_orders(|n| {
            let (mut p, source, replayed) = x_replayed_and_landed(n, false);
            let r = &mut p.r;
            let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
            let order = format!("source {source}, replay {replayed}, next {next}");
            // the landed source cannot be included, so a fork brings both
            if with_source {
                r.view_fork(&human(), "a", "u").unwrap();
            } else {
                new_view(r, &human(), "u");
                r.view_include(&human(), "u", &[next.to_string()]).unwrap();
            }
            assert_eq!(included(r, "u").contains(&source), with_source, "{order}");
            let want = Some(change_version(r, &next));
            assert_clean(r, "u", &p.x, want, &order);
            let p = reopen(p);
            assert_clean(&p.r, "u", &p.x, want, &order);
            (source < replayed, source < next)
        });
    }
}

#[test]
fn fac1339_t9_exclude_the_source_or_undo_the_next_write() {
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let r = &mut p.r;
        let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        let order = format!("source {source}, replay {replayed}, next {next}");
        let want = Some(change_version(r, &next));
        // the next write does not depend on the source: no cascade
        let out = r
            .view_exclude(&human(), "a", &[source.to_string()], false)
            .unwrap();
        assert!(out.cascaded.is_empty(), "{order}");
        assert_eq!(included(r, "a"), [next], "{order}");
        assert_clean(r, "a", &p.x, want, &order);
        // the source reads landed, so it cannot come back and merge after the next write
        let e = r.undo(&human(), "a", Some(&out.head), false).unwrap_err();
        assert_eq!(e.code, E_UNDO_LANDING, "{order}");
        (source < replayed, source < next)
    });
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let r = &mut p.r;
        let before = version(r, "a", &p.x);
        let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        let order = format!("source {source}, replay {replayed}, next {next}");
        r.undo(&human(), "a", None, false).unwrap();
        assert_eq!(included(r, "a"), [source], "{order}");
        assert_clean(r, "a", &p.x, before, &order);
        (source < replayed, source < next)
    });
}

/// A source that writes the text back: each source wrote the other's base, and the merge must
/// not order them in a circle.
#[test]
fn fac1339_t10_two_sources_that_undo_each_other() {
    all_orders(|n| {
        let mut p = project();
        let r = &mut p.r;
        let s1 = update(r, &human(), "a", &p.x, &format!("x in a {n}"));
        let s2 = update(r, &human(), "a", &p.x, "Text x.");
        new_view(r, &human(), "b");
        replay(r, &human(), "b", &[s1, s2]);
        land(r, "b");
        assert_clean(
            r,
            "a",
            &p.x,
            canon_version(r, &p.x),
            &format!("sources {s1} {s2}"),
        );
        let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        assert_eq!(change(r, &next).deps.len(), 1, "sources {s1} {s2}");
        assert!(![s1, s2].contains(&change(r, &next).deps[0]));
        let order = format!("sources {s1} {s2}, next {next}");
        let p = reopen(p);
        assert_clean(&p.r, "a", &p.x, Some(change_version(&p.r, &next)), &order);
        (s1 < s2, s1 < next)
    });
}

/// The live build of view `a` equals a merge of it from scratch, block `id` and conflicts.
fn assert_live_is_scratch(r: &Rdy, id: &str, order: &str) {
    let merged = r.store().reader().view_merge("a").unwrap();
    assert_eq!(view_conflicts(r, "a"), merged.conflicts, "{order}");
    let scratch = merged
        .state
        .blocks
        .get(&BlockId::parse(id).unwrap())
        .copied();
    assert_eq!(version(r, "a", id), scratch, "{order}");
}

/// Reopens the project when `again`.
fn reopen_if(p: P, again: bool) -> P {
    if again { reopen(p) } else { p }
}

/// View `a` writes `id` once more after the replay: the write depends on exactly `deps`, the
/// view reads it, live as from scratch, it lands, and the chain rules pass. After it lands the
/// view holds no conflict (ISSUE-7917). With `again`, the project is closed and opened before
/// and after the write.
fn next_lands(
    p: P,
    id: &str,
    again: bool,
    write_it: impl FnOnce(&mut P) -> Hash,
    deps: &[Hash],
    order: &str,
) -> (P, Hash) {
    let order = format!("reopened {again}: {order}");
    let mut p = reopen_if(p, again);
    assert_eq!(view_conflicts(&p.r, "a"), [], "before the write: {order}");
    assert_live_is_scratch(&p.r, id, &order);
    let next = write_it(&mut p);
    let order = format!("{order}, next {next}");
    assert_eq!(change(&p.r, &next).deps, deps, "{order}");
    let mut p = reopen_if(p, again);
    let want = Some(change_version(&p.r, &next));
    assert_clean(&p.r, "a", id, want, &order);
    assert_live_is_scratch(&p.r, id, &order);
    land_a(&mut p.r, id, want, &order);
    let p = reopen_if(p, again);
    assert_clean(&p.r, "a", id, want, &format!("after landing: {order}"));
    assert_live_is_scratch(&p.r, id, &order);
    (p, next)
}

#[test]
fn fac1339_t11_two_replayed_sources_of_one_block() {
    for again in [false, true] {
        all_orders(|n| {
            let mut p = project();
            let r = &mut p.r;
            let s1 = update(r, &human(), "a", &p.x, &format!("x one {n}"));
            let s2 = update(r, &human(), "a", &p.x, &format!("x two {n}"));
            new_view(r, &human(), "b");
            let res = replay(r, &human(), "b", &[s1, s2]);
            let (r1, r2) = (new_of(&res, &s1), new_of(&res, &s2));
            land(r, "b");
            let x = p.x.clone();
            let order = format!("sources {s1} {s2}, replays {r1} {r2}");
            let write_it = |p: &mut P| update(&mut p.r, &human(), "a", &p.x, &format!("x {n}"));
            let (_, next) = next_lands(p, &x, again, write_it, &[r2], &order);
            (s2 < r2, s2 < next)
        });
    }
}

#[test]
fn fac1339_t12_a_second_round_after_the_source_view_lands() {
    for again in [false, true] {
        all_orders(|n| {
            let (p, source, replayed) = x_replayed_and_landed(n, false);
            let x = p.x.clone();
            let order = format!("source {source}, replay {replayed}");
            let write_it = |p: &mut P| update(&mut p.r, &human(), "a", &p.x, &format!("x {n}"));
            let (p, first) = next_lands(p, &x, again, write_it, &[replayed], &order);
            let write_it = |p: &mut P| update(&mut p.r, &human(), "a", &p.x, &format!("y {n}"));
            let (_, second) = next_lands(p, &x, again, write_it, &[first], &order);
            (source < replayed, source < second)
        });
    }
}

#[test]
fn fac1339_t13_canon_moved_on_the_block() {
    for again in [false, true] {
        all_orders(|n| {
            let (mut p, source, replayed) = x_replayed_and_landed(n, false);
            let canon = update(&mut p.r, &human(), "k", &p.x, &format!("x in k {n}"));
            land(&mut p.r, "k");
            let x = p.x.clone();
            let order = format!("source {source}, replay {replayed}, k {canon}");
            let write_it = |p: &mut P| update(&mut p.r, &human(), "a", &p.x, &format!("x {n}"));
            let (_, next) = next_lands(p, &x, again, write_it, &[canon], &order);
            (source < replayed, source < next)
        });
    }
}

#[test]
fn fac1339_t14_a_replayed_update_and_delete_then_a_re_create() {
    for again in [false, true] {
        all_orders(|n| {
            let mut p = project();
            let r = &mut p.r;
            let s1 = update(r, &human(), "a", &p.y, &format!("y one {n}"));
            let s2 = h(&write(r, &human(), "a", json!([{"op": "delete", "id": p.y}])).change);
            new_view(r, &human(), "b");
            let res = replay(r, &human(), "b", &[s1, s2]);
            let (r1, r2) = (new_of(&res, &s1), new_of(&res, &s2));
            land(r, "b");
            let y = p.y.clone();
            let order = format!("sources {s1} {s2}, replays {r1} {r2}");
            let write_it = |p: &mut P| create_y(&mut p.r, &p.one, &p.y, n);
            let (_, next) = next_lands(p, &y, again, write_it, &[r2], &order);
            (s2 < r2, s2 < next)
        });
    }
}

/// The change plan of view `view`: each item as (kind, subject, edge), sorted.
fn plan_items(r: &Rdy, view: &str, order: &str) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = plan_rows(r, view, order)
        .iter()
        .map(|i| {
            let text = |k: &str| i[k].as_str().unwrap().to_string();
            (text("kind"), text("subject"), text("edge"))
        })
        .collect();
    out.sort();
    out
}

fn plan_rows(r: &Rdy, view: &str, order: &str) -> Vec<Value> {
    let query = PlanQuery {
        view: Some(view.into()),
        max_tokens: Some(100_000),
        ..Default::default()
    };
    let reply = r
        .read()
        .change_plan(&query, "work")
        .unwrap_or_else(|e| panic!("plan of view {view}, {order}: {e}"));
    serde_json::to_value(reply).unwrap()["items"]
        .as_array()
        .unwrap()
        .clone()
}

/// The plan items with the fixture's blocks by name: ids differ between two projects.
fn named(p: &P, items: Vec<(String, String, String)>) -> Vec<(String, String, String)> {
    let names = [
        (&p.one, "one"),
        (&p.x, "x"),
        (&p.y, "y"),
        (&p.z, "z"),
        (&p.w, "w"),
    ];
    let mut out: Vec<_> = items
        .into_iter()
        .map(|(kind, mut subject, edge)| {
            for (id, name) in names {
                subject = subject.replace(id.as_str(), name);
            }
            (kind, subject, edge)
        })
        .collect();
    out.sort();
    out
}

#[test]
fn fac1339_t15_the_plan_of_the_source_view() {
    all_orders(|n| {
        // the same write by a view with no source
        let want = {
            let mut p = project();
            update(&mut p.r, &human(), "k", &p.x, &format!("x in a {n}"));
            land(&mut p.r, "k");
            update(&mut p.r, &human(), "a", &p.x, &format!("x again {n}"));
            named(&p, plan_items(&p.r, "a", "no source"))
        };
        assert!(!want.is_empty());
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let next = update(&mut p.r, &human(), "a", &p.x, &format!("x again {n}"));
        let order = format!("source {source}, replay {replayed}, next {next}");
        assert_eq!(named(&p, plan_items(&p.r, "a", &order)), want, "{order}");
        land(&mut p.r, "a");
        assert_eq!(plan_items(&p.r, "a", &order), [], "{order}");
        (source < replayed, source < next)
    });
}

#[test]
fn fac1339_t16_the_plan_in_the_three_shapes() {
    // A: two sources of one block
    all_orders(|n| {
        let mut p = project();
        let r = &mut p.r;
        let s1 = update(r, &human(), "a", &p.x, &format!("x one {n}"));
        let s2 = update(r, &human(), "a", &p.x, &format!("x two {n}"));
        new_view(r, &human(), "b");
        replay(r, &human(), "b", &[s1, s2]);
        land(r, "b");
        let next = update(r, &human(), "a", &p.x, &format!("x {n}"));
        let order = format!("A: sources {s1} {s2}, next {next}");
        assert!(!plan_items(r, "a", &order).is_empty(), "{order}");
        land(r, "a");
        assert_eq!(plan_items(r, "a", &order), [], "{order}");
        (s1 < s2, s2 < next)
    });
    // B: the source view lands, then writes once more
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let r = &mut p.r;
        let first = update(r, &human(), "a", &p.x, &format!("x {n}"));
        let order = format!("B: source {source}, replay {replayed}, first {first}");
        assert!(!plan_items(r, "a", &order).is_empty(), "{order}");
        land(r, "a");
        assert_eq!(plan_items(r, "a", &order), [], "{order}");
        let second = update(r, &human(), "a", &p.x, &format!("y {n}"));
        let order = format!("{order}, second {second}");
        assert!(!plan_items(r, "a", &order).is_empty(), "{order}");
        land(r, "a");
        assert_eq!(plan_items(r, "a", &order), [], "{order}");
        (source < replayed, source < second)
    });
    // C: canon moved on the block
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let r = &mut p.r;
        update(r, &human(), "k", &p.x, &format!("x in k {n}"));
        land(r, "k");
        let order = format!("C: source {source}, replay {replayed}");
        assert_eq!(plan_items(r, "a", &order), [], "{order}");
        let next = update(r, &human(), "a", &p.x, &format!("x {n}"));
        let order = format!("{order}, next {next}");
        assert!(!plan_items(r, "a", &order).is_empty(), "{order}");
        land(r, "a");
        assert_eq!(plan_items(r, "a", &order), [], "{order}");
        (source < replayed, source < next)
    });
}

#[test]
fn fac1339_t17_a_view_of_only_sources_has_an_empty_plan() {
    all_orders(|n| {
        let (p, source, replayed) = x_replayed_and_landed(n, false);
        let order = format!("one source {source}, replay {replayed}");
        assert_eq!(plan_items(&p.r, "a", &order), [], "{order}");
        let mut p = project();
        let r = &mut p.r;
        let s1 = update(r, &human(), "a", &p.x, &format!("x one {n}"));
        let s2 = update(r, &human(), "a", &p.x, &format!("x two {n}"));
        new_view(r, &human(), "b");
        replay(r, &human(), "b", &[s1, s2]);
        land(r, "b");
        let order = format!("sources {s1} {s2}");
        assert_eq!(included(r, "a"), [s1, s2], "{order}");
        assert_eq!(plan_items(r, "a", &order), [], "{order}");
        (source < replayed, s1 < s2)
    });
}

#[test]
fn fac1339_t18_an_answer_to_the_source_views_plan_is_kept() {
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        let r = &mut p.r;
        let next = update(r, &human(), "a", &p.x, &format!("x again {n}"));
        let order = format!("source {source}, replay {replayed}, next {next}");
        let rows = plan_rows(r, "a", &order);
        let item = rows
            .iter()
            .find(|i| i["state"] == "open")
            .unwrap_or_else(|| panic!("no open item: {rows:?}"))["id"]
            .as_str()
            .unwrap()
            .to_string();
        r.answer_plan(
            &human(),
            "a",
            &[PlanAnswerInput {
                item: item.clone(),
                act: PlanAct::Confirm,
                reason: Some("still right".into()),
            }],
        )
        .unwrap_or_else(|e| panic!("answer, {order}: {e}"));
        let pr = r
            .propose(&human(), "a", "ok7", Some(common::TEST_SUMMARY))
            .unwrap_or_else(|e| panic!("propose, {order}: {e}"));
        let query = PlanQuery {
            proposal: Some(pr.r#ref.clone()),
            max_tokens: Some(100_000),
            ..Default::default()
        };
        let reply = serde_json::to_value(r.read().change_plan(&query, "work").unwrap()).unwrap();
        let row = reply["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == item.as_str())
            .unwrap_or_else(|| panic!("no item {item}: {reply}"));
        assert_eq!(row["answer"]["reason"], "still right", "{order}: {row}");
        (source < replayed, source < next)
    });
}

/// The source is justified and the next write is not: the view's net change is the next write
/// alone, as its proposal judges it.
#[test]
fn fac1339_t19_the_source_views_net_tensions_are_its_proposals() {
    all_orders(|n| {
        let mut p = project();
        let r = &mut p.r;
        // a claim, which is normative, in a stable doc
        let made = write(
            r,
            &human(),
            "st",
            json!([
                {"op": "create", "type": "section", "id": "$s", "parent": p.one, "fields": {"title": "Rules"}},
                {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "One holds."}
            ]),
        );
        let claim = made.created["$c"].clone();
        land_answered(r, "st");
        send(
            r,
            "st",
            &p.one,
            json!([{"op": "update", "id": p.one, "fields": {"lifecycle": "stable"}}]),
            None,
        );
        land_answered(r, "st");
        let source = send(
            r,
            "a",
            &claim,
            json!([{"op": "update", "id": claim, "body": format!("Held in a {n}.")}]),
            Some(clearer()),
        );
        new_view(r, &human(), "b");
        let replayed = new_of(&replay(r, &human(), "b", &[source]), &source);
        land_answered(r, "b");
        let next = send(
            r,
            "a",
            &claim,
            json!([{"op": "update", "id": claim, "body": format!("Held again {n}.")}]),
            None,
        );
        let order = format!("source {source}, replay {replayed}, next {next}");
        let listed: Vec<BlockId> = r
            .read()
            .view_net_tensions("a")
            .unwrap()
            .iter()
            .filter(|t| t.kind == TensionKind::UnjustifiedChange)
            .map(|t| t.blocks()[0].clone())
            .collect();
        let pr = r
            .propose(&human(), "a", "ok7", Some(common::TEST_SUMMARY))
            .unwrap_or_else(|e| panic!("propose, {order}: {e}"));
        let proposed: Vec<&Vec<String>> = pr
            .tensions
            .iter()
            .filter(|t| t.kind == TensionKind::UnjustifiedChange)
            .map(|t| &t.blocks)
            .collect();
        assert_eq!(proposed, [&vec![claim.clone()]], "the proposal, {order}");
        assert_eq!(
            listed,
            [BlockId::parse(&claim).unwrap()],
            "the view's listing, {order}"
        );
        (source < replayed, source < next)
    });
}

/// Lands `view` after confirming its open plan items, which stable content needs.
fn land_answered(r: &mut Rdy, view: &str) {
    let answers: Vec<PlanAnswerInput> = plan_rows(r, view, "before its landing")
        .iter()
        .filter(|i| i["state"] == "open")
        .map(|i| PlanAnswerInput {
            item: i["id"].as_str().unwrap().to_string(),
            act: PlanAct::Confirm,
            reason: Some("still right".into()),
        })
        .collect();
    if !answers.is_empty() {
        r.answer_plan(&human(), view, &answers).unwrap();
    }
    land(r, view);
}

/// A write to stable content by the human, citing a briefing of `about`.
fn send(
    r: &mut Rdy,
    view: &str,
    about: &str,
    ops: Value,
    justification: Option<Justification>,
) -> Hash {
    let cover = Coverage {
        ids: vec![about.to_string()],
        path: None,
    };
    let brief = r.read().brief(&Scope::Canon, &cover, None).unwrap();
    brief.register(&r.briefs());
    let request = WriteRequest {
        view: view.into(),
        ops: serde_json::from_value(ops).unwrap(),
        justification,
        message: format!("write to {view}"),
    };
    let sent = r
        .write_briefed(&human(), request, Some(brief.base.token))
        .unwrap_or_else(|e| panic!("write to {view}: {e}"));
    h(&sent.change)
}

fn clearer() -> Justification {
    Justification::Editorial {
        class: EditorialClass::Clarify,
        reason: "clearer".into(),
    }
}

/// A check on the next write reads canon's text before it, not the source's: the holder of a
/// change subject applies the view's changes ahead of it to the view's base.
#[test]
fn fac1339_t20_a_check_on_the_next_write_reads_canons_text_before_it() {
    all_orders(|n| {
        let (mut p, source, replayed) = x_replayed_and_landed(n, false);
        update(&mut p.r, &human(), "k", &p.x, &format!("x in k {n}"));
        land(&mut p.r, "k");
        let next = h(&p
            .r
            .write(
                &human(),
                WriteRequest {
                    view: "a".into(),
                    ops: serde_json::from_value(
                        json!([{"op": "update", "id": p.x, "body": format!("x again {n}")}]),
                    )
                    .unwrap(),
                    justification: Some(clearer()),
                    message: "next".into(),
                },
            )
            .unwrap()
            .change);
        let order = format!("source {source}, replay {replayed}, next {next}");
        let local = Local::new(p.r);
        let request = ReviewRequest::from_value(json!({
            "op": "run",
            "check": "meaning_preservation",
            "subject": next.to_string(),
        }))
        .unwrap();
        let reply = run_review(&local, &human(), "human:founder", false, None, request)
            .unwrap_or_else(|e| panic!("review, {order}: {e}"))
            .to_string();
        assert!(reply.contains(&format!("x in k {n}")), "{order}: {reply}");
        assert!(!reply.contains(&format!("x in a {n}")), "{order}: {reply}");
        (source < replayed, source < next)
    });
}

#[test]
fn ok7_replay_equal_result_agrees_in_any_hash_order() {
    // view t holds r0, a replay that moved x from canon's u to v. A second source reached v
    // from another base u2 and is replayed into t: its result is t's version, so it agrees. It
    // merges after r0 (its writer of v) whichever sorts first by hash, so no read of t ever
    // sees v against v
    let mut p = project();
    let r = &mut p.r;
    let mut orders = BTreeSet::new();
    for n in 0..64 {
        if orders.len() == 2 {
            break;
        }
        let body = format!("x v{n}");
        let s0 = update(r, &human(), &format!("a{n}"), &p.x, &body);
        let t = format!("t{n}");
        new_view(r, &human(), &t);
        let r0 = new_of(&replay(r, &human(), &t, &[s0]), &s0);
        let other = format!("s{n}");
        update(r, &human(), &other, &p.x, &format!("x u2 {n}"));
        let s1 = update(r, &human(), &other, &p.x, &body);
        assert_eq!(version(r, &other, &p.x), version(r, &t, &p.x));
        let res = replay(r, &human(), &t, &[s1]);
        assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
        let r1 = new_of(&res, &s1);
        assert!(change(r, &r1).deps.contains(&r0));
        assert!(!change(r, &r1).deps.contains(&s1));
        assert!(
            r.read()
                .conflicts(&Scope::View(t.clone()))
                .unwrap()
                .is_empty()
        );
        assert_eq!(version(r, &t, &p.x), version(r, &other, &p.x));
        orders.insert(r1 < r0);
    }
    // both hash orders ran
    assert_eq!(orders.len(), 2);
}

fn update_fields(r: &mut Rdy, view: &str, id: &str, title: &str) {
    write(
        r,
        &human(),
        view,
        json!([{"op": "update", "id": id, "fields": {"title": title}}]),
    );
}

#[test]
fn ok7_replay_append_failures_change_nothing() {
    // a failure at each frame of the replay's one batch (its changes, blocks, include, head
    // ref, moves and marker), and at its sync, leaves the log's refs, the sources and canon as
    // they were; the replay then succeeds whole
    fn ready() -> (tempfile::TempDir, Rdy, Hash, Hash) {
        let P {
            dir, mut r, x, y, ..
        } = project();
        let a = update(&mut r, &human(), "src", &x, "x a");
        let b = update(&mut r, &human(), "src", &y, "y b");
        new_view(&mut r, &human(), "t");
        (dir, r, a, b)
    }
    let (_d0, mut r0, a, b) = ready();
    let start = r0.store().log_end();
    replay(&mut r0, &human(), "t", &[a, b]);
    let mut kinds_seen = vec![];
    r0.store()
        .reader()
        .for_each_frame_from(start, r0.store().log_end(), |_, kind, _, _, _| {
            kinds_seen.push(rdy_store::codec::logical_kind(kind));
            Ok(())
        })
        .unwrap();
    // two changes with their blocks, the include, the head ref and the batch marker at least
    assert!(kinds_seen.len() >= 6, "{kinds_seen:?}");
    assert_eq!(
        kinds_seen
            .iter()
            .filter(|k| **k == kinds::BATCH_COMMIT)
            .count(),
        1,
        "one batch: {kinds_seen:?}"
    );
    for k in 0..=kinds_seen.len() {
        let (dir, mut r, a, b) = ready();
        let before = log_state(&r);
        let src = included(&r, "src");
        let canon = r.read().canon_head();
        if k < kinds_seen.len() {
            r.store_mut().fail_append_at_frame_for_tests(Some((k, 3)));
        } else {
            r.store_mut().fail_next_sync();
        }
        let e = r.view_replay(&human(), "t", &[a.to_string(), b.to_string()]);
        assert!(e.is_err(), "frame {k}");
        drop(r);
        let mut r = Rdy::open(dir.path()).unwrap();
        assert_eq!(log_state(&r).1, before.1, "frame {k}: refs");
        assert_eq!(r.read().canon_head(), canon, "frame {k}");
        assert_eq!(included(&r, "src"), src, "frame {k}");
        assert!(included(&r, "t").is_empty(), "frame {k}");
        r.fsck().unwrap();
        let res = replay(&mut r, &human(), "t", &[a, b]);
        assert_eq!(res.replayed.len(), 2, "frame {k}");
    }
}

#[test]
fn ok7_replay_owned_open_view_only() {
    let mut p = project();
    let r = &mut p.r;
    let c = update(r, &human(), "src", &p.x, "x c");
    let cs = vec![c.to_string()];
    let owner_text = "replay needs a view owned by this session";
    // absent
    let e = replay_err(r, &human(), "nope", &cs);
    assert_eq!(
        (e.code, e.message.as_str()),
        (E_NOT_FOUND, "no view \"nope\"")
    );
    // unowned
    new_view(r, &human(), "u");
    r.view_own(&founder(), "u", None).unwrap();
    assert!(r.read().view_head("u").unwrap().owner.is_none());
    let e = replay_err(r, &human(), "u", &cs);
    assert_eq!((e.code, e.message.as_str()), (E_VIEW_OWNER, owner_text));
    assert_eq!(
        e.fix,
        "use your own view, or ask the owner to hand it to you"
    );
    let e = replay_err(r, &agent("run-a"), "u", &cs);
    assert_eq!(e.code, E_VIEW_OWNER);
    // foreign-owned
    new_view(r, &agent("run-a"), "run-a");
    let e = replay_err(r, &human(), "run-a", &cs);
    assert_eq!((e.code, e.message.as_str()), (E_VIEW_OWNER, owner_text));
    let e = replay_err(r, &agent("run-b"), "run-a", &cs);
    assert_eq!(e.code, E_VIEW_OWNER);
    // closed: the closed-view refusal include gives
    new_view(r, &human(), "shut");
    r.view_close(&human(), &["shut".to_string()], "done")
        .unwrap();
    let e = replay_err(r, &human(), "shut", &cs);
    let inc = r.view_include(&human(), "shut", &cs).unwrap_err();
    assert_eq!(
        (e.code, &e.message, &e.fix),
        (inc.code, &inc.message, &inc.fix)
    );
    // a reader
    let reader = Session::human(HUMAN.into(), Role::Reader).unwrap();
    let e = replay_err(r, &reader, "t-none", &cs);
    assert_eq!(e.code, E_PERMISSION);
    assert_eq!(e.message, "role Reader cannot replay");
    // nothing above wrote
    let before = log_state(r);
    let _ = replay_err(r, &human(), "u", &cs);
    assert_eq!(log_state(r), before);
    // the human's work view, owned by the normalized cli owner: a direct and a classified
    // human session (with another valid run) both replay
    update(r, &human(), "work", &p.z, "z work");
    let classified = classify(HUMAN, Some(HUMAN), Some("another-run"), Role::Writer).unwrap();
    assert_eq!(classified.run.as_deref(), Some("cli"));
    let work_owner = r.read().view_head("work").unwrap().owner.clone().unwrap();
    assert_eq!(
        (work_owner.actor.as_str(), work_owner.run.as_deref()),
        (HUMAN, Some("cli"))
    );
    replay(r, &human(), "work", &[c]);
    replay(r, &classified, "work", &[c]);
    // an agent never replays into work
    let e = replay_err(r, &agent("run-a"), "work", &cs);
    assert_eq!(e.code, E_VIEW_OWNER);
    assert_eq!(e.message, "view \"work\" is the human's default view");
    // an agent replays into its own view
    replay(r, &agent("run-a"), "run-a", &[c]);
}

#[test]
fn ok7_one_undo_removes_the_whole_replay() {
    let mut p = project();
    let r = &mut p.r;
    let a = update(r, &human(), "src", &p.x, "x a");
    let b = update(r, &human(), "src", &p.y, "y b");
    new_view(r, &human(), "t");
    let res = replay(r, &human(), "t", &[a, b]);
    let news = included(r, "t");
    assert_eq!(news.len(), 2);
    // one undo of the Include removes both
    let u = r.undo(&human(), "t", Some(&res.head), false).unwrap();
    assert_eq!(u.undone, res.head);
    assert_eq!(u.kind, "include");
    assert_eq!(
        sorted(u.excluded.iter().map(|c| h(c)).collect()),
        sorted(news.clone())
    );
    assert!(included(r, "t").is_empty());
    // the undo of that undo puts both back
    let uu = r.undo(&human(), "t", Some(&u.op), false).unwrap();
    assert_eq!(
        sorted(uu.included.iter().map(|c| h(c)).collect()),
        sorted(news.clone())
    );
    assert_eq!(included(r, "t"), news);
    // the normal cascade rule: a write on a replay's result blocks the undo, or goes with it
    let ra = new_of(&res, &a);
    let w = update(r, &human(), "t", &p.x, "x after the replay");
    assert!(change(r, &w).deps.contains(&ra));
    let e = r.undo(&human(), "t", Some(&res.head), false).unwrap_err();
    assert_eq!(e.code, E_UNDO_BLOCKED);
    let u = r.undo(&human(), "t", Some(&res.head), true).unwrap();
    assert_eq!(u.cascaded, vec![w.to_string()]);
    assert!(included(r, "t").is_empty());
    // the landed-work rule: once the replay lands, its undo is refused
    new_view(r, &human(), "t2");
    let res = replay(r, &human(), "t2", &[a, b]);
    land(r, "t2");
    let e = r.undo(&human(), "t2", Some(&res.head), false).unwrap_err();
    assert_eq!(e.code, E_UNDO_LANDING);
    // the sources and their view are as they were
    assert!(included(r, "src").contains(&a) && included(r, "src").contains(&b));
}

fn incoming(_: &mut dyn ObjectSource, _: &UploadFacts) -> Result<TagChoice, StreamError> {
    Ok(TagChoice::Incoming)
}

#[test]
fn ok7_replay_survives_reindex_dump_and_take() {
    let mut p = project();
    let r = &mut p.r;
    // view t holds a replay conflict on x and a clean replay of y; view c holds a clean replay
    // only, to land and tag
    let sx = update(r, &human(), "src", &p.x, "x src");
    let sy = update(r, &human(), "src", &p.y, "y src");
    new_view(r, &human(), "t");
    update(r, &human(), "t", &p.x, "x t");
    let res = replay(r, &human(), "t", &[sx, sy]);
    assert_eq!(res.conflicts.len(), 1);
    new_view(r, &human(), "c");
    let landed = replay(r, &human(), "c", &[sy]);
    let ry = new_of(&landed, &sy);
    land(r, "c");
    r.tag(&founder(), "v1.0.0", None, None).unwrap();
    // the conflicts as the view now records them (the landing moved canon under it)
    let ids: Vec<String> = r
        .read()
        .conflicts(&Scope::View("t".into()))
        .unwrap()
        .iter()
        .map(|c| c.id.to_string())
        .collect();
    assert!(!ids.is_empty());
    let news: Vec<Hash> = res.replayed.iter().map(|x| h(&x.change)).collect();
    let frames = |r: &Rdy| -> Vec<(u8, Vec<u8>)> {
        news.iter()
            .chain([&ry])
            .map(|c| r.read().reader().get_kind_raw(kinds::CHANGE, c).unwrap())
            .collect()
    };
    let check = |r: &Rdy, what: &str| {
        let got: Vec<String> = r
            .read()
            .conflicts(&Scope::View("t".into()))
            .unwrap()
            .iter()
            .map(|c| c.id.to_string())
            .collect();
        assert_eq!(got, ids, "{what}");
        for x in &res.replayed {
            assert_eq!(
                change(r, &h(&x.change)).links.replayed_from,
                Some(h(&x.source)),
                "{what}"
            );
        }
        assert_eq!(
            sorted(res.replayed.iter().map(|x| h(&x.source)).collect()),
            sorted(vec![sx, sy])
        );
        assert_eq!(change(r, &ry).links.replayed_from, Some(sy), "{what}");
    };
    let before = frames(r);
    check(r, "before");
    // reindex
    r.reindex().unwrap();
    check(r, "reindex");
    assert_eq!(frames(r), before);
    // dump and load
    let file = p.dir.path().join("all.rdydump");
    r.read().dump(&file).unwrap();
    let loaded_dir = p.dir.path().join("loaded");
    load::load(&file, &loaded_dir).unwrap();
    let loaded = Rdy::open(&loaded_dir).unwrap();
    check(&loaded, "load");
    assert_eq!(frames(&loaded), before);
    loaded.fsck().unwrap();
    drop(loaded);
    // take: a holder of the tag's closure keeps the landed replay and its source link
    let src_store = r.store();
    let reader = src_store.reader();
    let tag = reader
        .tags()
        .unwrap()
        .into_iter()
        .find(|(n, _, _)| n == "v1.0.0")
        .unwrap();
    let cl = closure(&reader, tag.1, &BTreeSet::new()).unwrap();
    let repo = reader.repo_id().unwrap().unwrap();
    let header = StreamHeader::tag_history(
        reader.store_features().unwrap(),
        repo,
        tag.1,
        cl.prerequisites.clone(),
    );
    let sync = p.dir.path().join("v1.rdysync");
    let mut source = StoreSource {
        reader: &reader,
        end: END_OF_LOG,
    };
    write_batch(
        &mut source,
        &header,
        &cl.records,
        File::create(&sync).unwrap(),
    )
    .unwrap();
    let mut holder = rdy_store::Store::create_holder(&p.dir.path().join("holder"), repo).unwrap();
    let target = UploadTarget {
        tag: "v1.0.0".into(),
        landing: tag.2.landing,
    };
    holder
        .take_batches(&[File::open(&sync).unwrap()], &target, incoming)
        .unwrap_or_else(|e| panic!("take: {e:?}"));
    let held = holder.reader().change(&ry).unwrap();
    assert_eq!(held.links.replayed_from, Some(sy));
    assert_eq!(
        holder.reader().get_kind_raw(kinds::CHANGE, &ry).unwrap(),
        reader.get_kind_raw(kinds::CHANGE, &ry).unwrap()
    );
    // the source is a carried reference of the replay, so the holder holds it too
    assert!(holder.reader().has_kind(kinds::CHANGE, &sy).unwrap());
}

/// Block id `zq-<n in Crockford base32>`.
fn numbered(mut n: usize) -> BlockId {
    let mut body = [b'0'; 5];
    for at in (0..5).rev() {
        body[at] = rdy_model::CROCKFORD[n % 32];
        n /= 32;
    }
    BlockId::parse(&format!("zq-{}", std::str::from_utf8(&body).unwrap())).unwrap()
}

/// A project with `n` sources in view `big`, each of `ops` creates of prose bodies of `body`
/// bytes, written straight to the store; the project is reopened.
fn big_sources(n: usize, ops: usize, body: usize) -> (P, Vec<Hash>) {
    let P {
        dir,
        mut r,
        seed,
        one,
        x,
        y,
        z,
        w,
    } = project();
    let parent = BlockId::parse(&one).unwrap();
    let template = r
        .read()
        .materialized(&Scope::Canon)
        .unwrap()
        .get(&BlockId::parse(&x).unwrap())
        .unwrap()
        .clone();
    let mut out = vec![];
    for i in 0..n {
        let ops: Vec<Op> = (0..ops)
            .map(|j| {
                let mut b = template.clone();
                b.id = numbered(i * 10_000 + j);
                b.parent = Some(parent.clone());
                b.body = "b".repeat(body);
                b.read_identity = None;
                Op::Create { block: b }
            })
            .collect();
        let c = Change {
            view: "big".into(),
            ops,
            deps: vec![],
            provenance: human().provenance(),
            justification: None,
            message: format!("big {i}"),
            links: ChangeLinks::default(),
            read_identity: None,
        };
        out.push(r.store_mut().commit_to_view("big", c).unwrap());
    }
    r.close().unwrap();
    let r = Rdy::open(dir.path()).unwrap();
    (
        P {
            dir,
            r,
            seed,
            one,
            x,
            y,
            z,
            w,
        },
        out,
    )
}

#[test]
fn ok7_replay_limits_precede_allocation() {
    let limit = (
        E_LIMIT,
        "replay accepts at most 1000 changes, 10000 ops and 16777216 encoded bytes".to_string(),
        "replay a smaller set of changes".to_string(),
    );
    let as_tuple = |e: RdyError| (e.code, e.message, e.fix);
    // the input count, before duplicates collapse
    let mut p = project();
    let c = update(&mut p.r, &human(), "src", &p.x, "x c");
    new_view(&mut p.r, &human(), "t");
    let before = log_state(&p.r);
    let many = vec![c.to_string(); 1001];
    assert_eq!(as_tuple(replay_err(&mut p.r, &human(), "t", &many)), limit);
    assert_eq!(log_state(&p.r), before);
    let e = replay_err(&mut p.r, &human(), "t", &[]);
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_BAD_INPUT,
            "name at least one change to replay",
            "call rdy_view with op replay and changes, or rdy view replay <view> <change>..."
        )
    );
    // an id not in the full-hash form, and a change the store lacks
    let e = replay_err(&mut p.r, &human(), "t", &[c.to_string().to_uppercase()]);
    assert_eq!(e.code, E_BAD_INPUT);
    let e = replay_err(&mut p.r, &human(), "t", &[Hash::of(b"none").to_string()]);
    assert_eq!(e.code, E_NOT_FOUND);
    // exactly 1000 copies of one id are accepted
    let ok = vec![c.to_string(); 1000];
    assert_eq!(
        p.r.view_replay(&human(), "t", &ok).unwrap().replayed.len(),
        1
    );
    // the op count, over all sources
    let (mut p, big) = big_sources(2, 5_001, 1);
    new_view(&mut p.r, &human(), "t");
    let before = log_state(&p.r);
    let input: Vec<String> = big.iter().map(|c| c.to_string()).collect();
    assert_eq!(as_tuple(replay_err(&mut p.r, &human(), "t", &input)), limit);
    assert_eq!(log_state(&p.r), before);
    // exactly one source fits
    assert_eq!(
        p.r.view_replay(&human(), "t", &input[..1])
            .unwrap()
            .replayed
            .len(),
        1
    );
    // the encoded bytes of the new changes, over all of them
    let (mut p, big) = big_sources(2, 9, 1_000_000);
    new_view(&mut p.r, &human(), "t");
    let before = log_state(&p.r);
    let input: Vec<String> = big.iter().map(|c| c.to_string()).collect();
    let read = p.r.read().reader().frames_read();
    assert_eq!(as_tuple(replay_err(&mut p.r, &human(), "t", &input)), limit);
    assert_eq!(log_state(&p.r), before);
    // the stored lengths are checked before a source is read: the second source, which the
    // first leaves no room for, is never read or decoded
    assert_eq!(
        p.r.read().reader().frames_read() - read,
        1,
        "only the first source was read"
    );
    // a cycle among the selected sources (a content-addressed log holds none, so the order is
    // checked directly)
    let (a, b, c) = (Hash::of(b"a"), Hash::of(b"b"), Hash::of(b"c"));
    let cycle = (
        E_BAD_INPUT,
        "the selected replay changes contain a dependency cycle".to_string(),
        "choose changes with an acyclic dependency order".to_string(),
    );
    let e = replay_order_for_tests(&[(a, vec![b]), (b, vec![a]), (c, vec![])]).unwrap_err();
    assert_eq!(as_tuple(e), cycle);
    let e = replay_order_for_tests(&[(a, vec![a])]).unwrap_err();
    assert_eq!(as_tuple(e), cycle);
    // the order is Kahn's, ready set ascending, edges only inside the selection
    let order =
        replay_order_for_tests(&[(c, vec![]), (a, vec![c, Hash::of(b"x")]), (b, vec![])]).unwrap();
    // b and c are ready at once; a waits for c
    let want = match (c < b, a < b) {
        (true, true) => vec![c, a, b],
        (true, false) => vec![c, b, a],
        (false, _) => vec![b, c, a],
    };
    assert_eq!(order, want);
    // a removed source: the redaction refusal, nothing written
    let mut p = project();
    let secret = write(
        &mut p.r,
        &human(),
        "src",
        json!([{"op": "create", "type": "prose", "id": "$s", "parent": p.one, "body": "A secret."}]),
    );
    let s = h(&secret.change);
    let sid = BlockId::parse(&secret.created["$s"]).unwrap();
    new_view(&mut p.r, &human(), "t");
    p.r.close().unwrap();
    authorized_batch_fixture(
        &p.dir.path().join(".rdy/store"),
        &[RequestSpec::new(
            "redact",
            vec![RedactTarget::AllVersions(sid)],
        )],
        &FixtureOptions::approved(Proof::local_human()),
    );
    let mut r = Rdy::open(p.dir.path()).unwrap();
    let before = log_state(&r);
    let e = replay_err(&mut r, &human(), "t", &[s.to_string()]);
    assert_eq!(e.code, E_REDACTED, "{e}");
    assert_eq!(log_state(&r), before);
}

/// The dump `file` written again at `out` with its header store set by `store`: the same files
/// and batches, a valid trailer, a hand-made manifest.
fn rewrite_store(
    file: &std::path::Path,
    out: &std::path::Path,
    store: impl FnOnce(&mut rdy_store::format::StoreFeatures),
) {
    use rdy_store::dump::{DumpItem, DumpReader, DumpWriter, RemovalTally};
    use rdy_store::format::DumpStore;
    let (mut rd, _, mut header) =
        DumpReader::open(std::io::BufReader::new(File::open(file).unwrap())).unwrap();
    let mut items = vec![];
    while let Some(item) = rd.next().unwrap() {
        items.push(item);
    }
    match &mut header.store {
        DumpStore::Features(m) => store(m),
        DumpStore::Legacy(n) => panic!("a feature dump, not store format {n}"),
    }
    let mut w = DumpWriter::new(File::create(out).unwrap(), &header).unwrap();
    let mut tally = RemovalTally::default();
    for item in &items {
        match item {
            DumpItem::File { path, bytes } => w.file(path, bytes).unwrap(),
            DumpItem::Batch(b) => {
                tally.observe(b).unwrap();
                w.batch(b).unwrap();
            }
        }
    }
    w.finish(tally.facts().unwrap()).unwrap();
}

/// A dump chain crosses a feature's first use: a full dump, an increment, one replay (the first
/// use of `view_replay`), then an increment after it. The chain loads, passes fsck, and holds the
/// grown manifest. A manifest that lost or changed a feature never follows, with the existing
/// texts.
#[test]
fn ok4_a_dump_chain_crosses_a_first_use() {
    use rdy_engine::dump::chain_end_of;
    use rdy_store::dump_chain::ChainEnd;
    use rdy_store::format::{
        DumpStore, FEATURE_DISPUTE, FEATURE_VIEW_REPLAY, StoreFeatures, registered_features,
    };
    let export_fix =
        "follow the newest file of this store's chain, or start a new chain with rdy dump";
    let load_fix = "pass the full dump, then each increment in chain order";
    let json = |m: &StoreFeatures| String::from_utf8(m.to_json()).unwrap();
    let mut p = project();
    let d = p.dir.path().to_path_buf();
    let (full, inc1, inc2) = (
        d.join("full.rdydump"),
        d.join("inc1.rdydump"),
        d.join("inc2.rdydump"),
    );
    let r = &mut p.r;
    let sx = update(r, &human(), "src", &p.x, "x src");
    r.read().dump(&full).unwrap();
    update(r, &human(), "src", &p.y, "y src");
    r.read().dump_after_file(&full, &inc1).unwrap();
    let before = r.read().reader().store_features().unwrap();
    assert!(!before.has(FEATURE_VIEW_REPLAY));
    // the replay is the feature's first use: the manifest grows
    new_view(r, &human(), "t");
    replay(r, &human(), "t", &[sx]);
    let after = r.read().reader().store_features().unwrap();
    assert!(after.has(FEATURE_VIEW_REPLAY));
    assert!(before.is_subset_of(&after) && before != after);
    // the increment after the first use follows the newest file of the chain
    let s = r.read().dump_after_file(&inc1, &inc2).unwrap();
    assert!(s.out.is_some());
    assert_eq!(s.store_format, DumpStore::Features(after.clone()));
    // the chain loads, passes fsck and holds the grown manifest
    let loaded = d.join("loaded");
    let summary = load::load_chain(&[full.clone(), inc1.clone(), inc2.clone()], &loaded, None)
        .unwrap_or_else(|e| panic!("chain load: {e}"));
    assert_eq!(summary.store_format, DumpStore::Features(after.clone()));
    let l = Rdy::open(&loaded).unwrap();
    l.fsck().unwrap();
    assert_eq!(l.read().reader().store_features().unwrap(), after);
    assert_eq!(
        included(&l, "t").len(),
        included(r, "t").len(),
        "the replay is in the loaded view"
    );
    drop(l);

    // export: a previous file that names a feature this store lacks (a shrink) is refused
    let prev = chain_end_of(&inc2, &mut File::open(&inc2).unwrap()).unwrap();
    let dispute: Vec<_> = registered_features()
        .into_iter()
        .filter(|f| f.name == FEATURE_DISPUTE)
        .collect();
    let grown = after.merged(&dispute);
    let out = d.join("never.rdydump");
    let e = r
        .read()
        .dump_after(
            &ChainEnd {
                store_format: DumpStore::Features(grown.clone()),
                ..prev.clone()
            },
            &out,
        )
        .unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_DUMP_CHAIN,
            format!(
                "previous dump is of store features {}, but this store is of store features {}",
                json(&grown),
                json(&after)
            )
            .as_str(),
            export_fix
        )
    );
    // and so is one whose feature has another required version (a changed feature)
    let mut changed = after.clone();
    changed.features[0].required_rdy = "0.0.1".into();
    let e = r
        .read()
        .dump_after(
            &ChainEnd {
                store_format: DumpStore::Features(changed.clone()),
                ..prev.clone()
            },
            &out,
        )
        .unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_DUMP_CHAIN,
            format!(
                "previous dump is of store features {}, but this store is of store features {}",
                json(&changed),
                json(&after)
            )
            .as_str(),
            export_fix
        )
    );
    assert!(!out.exists());

    // load: an increment whose manifest lost a feature of the file before it is refused
    let shrunk = d.join("inc1-shrunk.rdydump");
    rewrite_store(&inc1, &shrunk, |m| {
        m.features.retain(|f| f.name != "object_encoding")
    });
    let to = d.join("never-a");
    let e = load::load_chain(&[full.clone(), shrunk.clone(), inc2.clone()], &to, None).unwrap_err();
    let mut lost = before.clone();
    lost.features.retain(|f| f.name != "object_encoding");
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_DUMP_CHAIN,
            format!(
                "{} is of store features {}, but the chain is of store features {}",
                shrunk.display(),
                json(&lost),
                json(&before)
            )
            .as_str(),
            load_fix
        )
    );
    assert!(!to.join(".rdy").exists());
    // and so is one whose feature changed its required version
    let bent = d.join("inc2-changed.rdydump");
    rewrite_store(&inc2, &bent, |m| {
        m.features[0].required_rdy = "0.0.1".into()
    });
    let mut bent_store = after.clone();
    bent_store.features[0].required_rdy = "0.0.1".into();
    let to = d.join("never-b");
    let e = load::load_chain(&[full, inc1, bent.clone()], &to, None).unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_DUMP_CHAIN,
            format!(
                "{} is of store features {}, but the chain is of store features {}",
                bent.display(),
                json(&bent_store),
                json(&before)
            )
            .as_str(),
            load_fix
        )
    );
    assert!(!to.join(".rdy").exists());
}

// ---- fac1398 (D-NV9BT): no change lands on one that canon holds only as a replay ----

fn propose(r: &mut Rdy, view: &str, changes: Option<&[Hash]>) -> Result<ProposalInfo, RdyError> {
    r.propose_plan(
        &human(),
        ProposePlanRequest {
            view,
            title: "fac1398",
            changes: changes
                .map(|c| c.iter().map(ToString::to_string).collect::<Vec<_>>())
                .as_deref(),
            summary: Some(common::TEST_SUMMARY),
            alternatives: None,
            plan_answers: &[],
        },
    )
}

/// Lands version `p` and checks canon's chain rules.
fn land_checked(r: &mut Rdy, p: &ProposalInfo) -> Hash {
    common::confirm_exceptions(r, &founder(), p);
    let l = r
        .land(&founder(), &p.id)
        .unwrap_or_else(|e| panic!("land {}: {e}", p.r#ref))
        .parse()
        .unwrap();
    canon_chain_rules(r).unwrap_or_else(|e| panic!("after landing {}: {e}", p.r#ref));
    l
}

/// The refusal that a propose of `view` gets, and writes nothing. A propose that takes the
/// selection lands it, so that the failure names what the landing does to canon.
fn refused(r: &mut Rdy, view: &str, changes: Option<&[Hash]>) -> RdyError {
    let before = (
        log_state(r),
        included(r, view),
        r.read().view_head(view).map(|h| h.head),
    );
    match propose(r, view, changes) {
        Ok(p) => {
            let l = land_checked(r, &p);
            panic!("propose took {view:?} as {} and it landed as {l}", p.r#ref)
        }
        Err(e) => {
            let after = (
                log_state(r),
                included(r, view),
                r.read().view_head(view).map(|h| h.head),
            );
            assert_eq!(after, before, "a refused propose writes nothing: {e}");
            e
        }
    }
}

/// The whole refusal of D-NV9BT: `want` is each named change with the text of its issue, in the
/// order of the fix line.
fn assert_replay_refusal(e: &RdyError, want: &[(Hash, String)]) {
    assert_eq!(e.code, E_DEPS_MISSING, "{e:?}");
    assert_eq!(
        e.message,
        format!(
            "{} changes build on a change that canon holds only as a replay",
            want.len()
        )
    );
    let shorts = want
        .iter()
        .map(|w| w.0.short())
        .collect::<Vec<_>>()
        .join(", ");
    let ids = want
        .iter()
        .map(|w| w.0.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        e.fix,
        format!(
            "replay {shorts} into a new view, then propose that view: rdy view new <name>, then rdy view replay <name> {ids} (MCP: rdy_view with op create, then op replay)"
        )
    );
    let got: Vec<(&str, &str, &str, bool)> = e
        .issues
        .iter()
        .map(|i| {
            (
                i.code,
                i.message.as_str(),
                i.fix.as_str(),
                i.block.is_none(),
            )
        })
        .collect();
    let fixes: Vec<String> = want
        .iter()
        .map(|w| format!("replay {} into a new view", w.0.short()))
        .collect();
    let want: Vec<(&str, &str, &str, bool)> = want
        .iter()
        .zip(&fixes)
        .map(|(w, f)| (E_DEPS_MISSING, w.1.as_str(), f.as_str(), true))
        .collect();
    assert_eq!(got, want);
}

/// The issue of `c`, which depends on `dep`, held by canon only as `replay`.
fn on_replay(c: Hash, dep: Hash, replay: Hash) -> (Hash, String) {
    let text = format!(
        "{} depends on {}, which canon holds only as its replay {}",
        c.short(),
        dep.short(),
        replay.short()
    );
    (c, text)
}

/// The issue of `c`, which builds on the named change `dep`.
fn on_named(c: Hash, dep: Hash) -> (Hash, String) {
    let text = format!(
        "{} depends on {}, which needs a replay",
        c.short(),
        dep.short()
    );
    (c, text)
}

/// Replays `sources` into a new view `b` and lands it: their replays.
fn replay_and_land(r: &mut Rdy, sources: &[Hash]) -> Vec<Hash> {
    new_view(r, &human(), "b");
    let res = replay(r, &human(), "b", sources);
    let p = propose(r, "b", None).unwrap();
    land_checked(r, &p);
    sources.iter().map(|s| new_of(&res, s)).collect()
}

/// The way on, as the refusal's own fix line gives it: the ids of its command, replayed together
/// into a new view `n`, proposed and landed.
fn way_on(r: &mut Rdy, e: &RdyError) -> Hash {
    let ids = e
        .fix
        .split_once("rdy view replay <name> ")
        .and_then(|(_, rest)| rest.split_once(" (MCP"))
        .unwrap_or_else(|| panic!("no replay command in {:?}", e.fix))
        .0;
    let sources: Vec<Hash> = ids.split(' ').map(h).collect();
    new_view(r, &human(), "n");
    replay(r, &human(), "n", &sources);
    let p = propose(r, "n", None).unwrap_or_else(|e| panic!("propose n: {e:?}"));
    land_checked(r, &p)
}

/// View `a` writes x twice (C, then D on C), and view `b` replays C and lands: (C, D, C').
fn d_on_a_replayed_c() -> (P, Hash, Hash, Hash) {
    let mut p = project();
    let r = &mut p.r;
    let c = update(r, &human(), "a", &p.x, "x in a");
    let d = update(r, &human(), "a", &p.x, "x again");
    assert_eq!(change(r, &d).deps, [c]);
    let replayed = replay_and_land(r, &[c])[0];
    (p, c, d, replayed)
}

#[test]
fn fac1398_t1_propose_refuses_a_change_built_on_a_replayed_change() {
    let (mut p, c, d, replayed) = d_on_a_replayed_c();
    let e = refused(&mut p.r, "a", None);
    assert_replay_refusal(&e, &[on_replay(d, c, replayed)]);
    canon_chain_rules(&p.r).unwrap();
}

#[test]
fn fac1398_t2_every_change_that_builds_on_one_is_named() {
    let mut p = project();
    let r = &mut p.r;
    let c1 = update(r, &human(), "a", &p.x, "x in a");
    let c2 = update(r, &human(), "a", &p.y, "y in a");
    let d = update(r, &human(), "a", &p.x, "x again");
    let e_ = update(r, &human(), "a", &p.x, "x a third time");
    let f = update(r, &human(), "a", &p.x, "x a fourth time");
    // G builds on F, which is named, and directly on the replayed C2
    let g = h(&write(
        r,
        &human(),
        "a",
        json!([
            {"op": "update", "id": p.x, "body": "x with y"},
            {"op": "update", "id": p.y, "body": "y with x"}
        ]),
    )
    .change);
    assert_eq!(change(r, &e_).deps, [d]);
    assert_eq!(change(r, &f).deps, [e_]);
    assert_eq!(sorted(change(r, &g).deps), sorted(vec![f, c2]));
    let replays = replay_and_land(r, &[c1, c2]);
    let e = refused(r, "a", None);
    assert_replay_refusal(
        &e,
        &[
            on_replay(d, c1, replays[0]),
            on_named(e_, d),
            on_named(f, e_),
            on_replay(g, c2, replays[1]),
        ],
    );
}

#[test]
fn fac1398_t3_the_way_on_lands_the_named_changes() {
    let mut p = project();
    let r = &mut p.r;
    let c = update(r, &human(), "a", &p.x, "x in a");
    let d = update(r, &human(), "a", &p.x, "x again");
    let e_ = update(r, &human(), "a", &p.x, "x a third time");
    let replayed = replay_and_land(r, &[c])[0];
    let e = refused(r, "a", None);
    assert_replay_refusal(&e, &[on_replay(d, c, replayed), on_named(e_, d)]);
    let l = way_on(r, &e);
    assert_eq!(r.store().landing_of(&d).unwrap(), Some(l));
    assert_eq!(r.store().landing_of(&e_).unwrap(), Some(l));
    assert_eq!(canon_version(r, &p.x), version(r, "a", &p.x));
}

#[test]
fn fac1398_t4_a_waiting_version_is_refused_at_approve_and_land() {
    let mut p = project();
    let r = &mut p.r;
    let c = update(r, &human(), "a", &p.x, "x in a");
    let d = update(r, &human(), "a", &p.x, "x again");
    new_view(r, &human(), "b");
    let replayed = new_of(&replay(r, &human(), "b", &[c]), &c);
    // D alone cannot wait: until the replay lands, C is an ordinary miss, and after it propose
    // refuses D
    let alone = propose(r, "a", Some(&[d])).unwrap_err();
    assert_eq!(
        (alone.code, alone.message.as_str()),
        (
            E_DEPS_MISSING,
            "the proposal is not closed under dependencies: 1 missing"
        )
    );
    let waiting = propose(r, "a", Some(&[c, d])).unwrap();
    let b = propose(r, "b", None).unwrap();
    land_checked(r, &b);
    let want = [on_replay(d, c, replayed)];
    // the queue does not judge it: the list of readiness checks is closed
    let queue = r
        .read()
        .pending(&PendingQuery {
            person: HUMAN.into(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .unwrap();
    let card = queue
        .items
        .iter()
        .find(|i| i.kind == ItemKind::Approve && i.r#ref == waiting.r#ref)
        .unwrap_or_else(|| panic!("no approve card: {:?}", queue.not_ready))
        .card_hash
        .clone();
    let before = log_state(r);
    let e = r.land(&founder(), &waiting.id).unwrap_err();
    assert_replay_refusal(&e, &want);
    assert_eq!(log_state(r), before, "land");
    for (option, shown) in [
        ("approve", None),
        ("approve", Some(card.clone())),
        ("approve", Some(Hash::of(b"another card").to_string())),
    ] {
        let e = r
            .answer(
                &founder(),
                HUMAN,
                AnswerRequest {
                    r#ref: waiting.r#ref.clone(),
                    option: option.into(),
                    card_hash: shown.clone(),
                    note: None,
                    relay: RelayInput::default(),
                    brief: None,
                },
            )
            .unwrap_err();
        assert_replay_refusal(&e, &want);
        assert_eq!(log_state(r), before, "{option} {shown:?}");
    }
    let e = r.land_by_policy(&agent("r1"), &waiting.id).unwrap_err();
    assert_replay_refusal(&e, &want);
    assert_eq!(log_state(r), before, "policy");
    canon_chain_rules(r).unwrap();
}

#[test]
fn fac1398_t5_a_replayed_change_alone_is_no_refusal() {
    let mut p = project();
    let r = &mut p.r;
    let c = update(r, &human(), "a", &p.x, "x in a");
    let other = update(r, &human(), "a", &p.y, "y in a");
    new_view(r, &human(), "only");
    r.view_include(&human(), "only", &[c.to_string()]).unwrap();
    replay_and_land(r, &[c]);
    // every change of "only" reads landed: the landing of its version refuses it
    let prop = propose(r, "only", None).unwrap();
    let before = log_state(r);
    let only = r.land(&founder(), &prop.id).unwrap_err();
    assert_eq!(only.code, E_ALREADY_LANDED, "{only:?}");
    assert_eq!(log_state(r), before);
    let prop = propose(r, "a", None).unwrap();
    let carried = r.read().reader().proposal(&h(&prop.id)).unwrap().changes;
    assert_eq!(carried, [other]);
    let l = land_checked(r, &prop);
    assert_eq!(r.store().landing_of(&other).unwrap(), Some(l));
}

#[test]
fn fac1398_t6_a_selection_is_judged_by_what_it_names() {
    let (mut p, c, d, replayed) = d_on_a_replayed_c();
    let r = &mut p.r;
    let other = update(r, &human(), "a", &p.y, "y in a");
    let e = refused(r, "a", Some(&[d]));
    assert_replay_refusal(&e, &[on_replay(d, c, replayed)]);
    let prop = propose(r, "a", Some(&[other])).unwrap();
    let l = land_checked(r, &prop);
    assert_eq!(r.store().landing_of(&other).unwrap(), Some(l));
    assert_eq!(r.store().landing_of(&d).unwrap(), None);
}

#[test]
fn fac1398_t7_the_way_on_over_a_block_canon_changed() {
    let (mut p, c, d, replayed) = d_on_a_replayed_c();
    let r = &mut p.r;
    update(r, &human(), "k", &p.x, "x in k");
    let k = propose(r, "k", None).unwrap();
    land_checked(r, &k);
    let e = refused(r, "a", None);
    assert_replay_refusal(&e, &[on_replay(d, c, replayed)]);
    new_view(r, &human(), "n");
    replay(r, &human(), "n", &[d]);
    let conflicts = view_conflicts(r, "n");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    let base = conflicts[0].base.unwrap().to_string();
    write(
        r,
        &human(),
        "n",
        json!([{"op": "update", "id": p.x, "base": base, "body": "x settled"}]),
    );
    let prop = propose(r, "n", None).unwrap_or_else(|e| panic!("propose n: {e:?}"));
    let l = land_checked(r, &prop);
    assert_eq!(r.store().landing_of(&d).unwrap(), Some(l));
    assert_eq!(canon_version(r, &p.x), version(r, "n", &p.x));
}

#[test]
fn fac1398_t8_the_view_keeps_its_changes_and_text() {
    let (mut p, c, d, replayed) = d_on_a_replayed_c();
    let r = &mut p.r;
    let text = version(r, "a", &p.x);
    let lb = r.store().landing_of(&replayed).unwrap().unwrap();
    let e = refused(r, "a", None);
    let shows = |r: &Rdy| {
        assert_eq!(included(r, "a"), [c, d]);
        assert_eq!(version(r, "a", &p.x), text);
        assert_eq!(r.store().landing_of(&c).unwrap(), Some(lb));
    };
    shows(r);
    assert_eq!(r.store().landing_of(&d).unwrap(), None);
    let l = way_on(r, &e);
    shows(r);
    assert_eq!(r.store().landing_of(&d).unwrap(), Some(l));
}

#[test]
fn fac1398_t9_a_pinned_view_gets_the_replay_refusal() {
    let (mut p, source, replayed) = x_replayed_and_landed(0, true);
    let r = &mut p.r;
    let next = update(r, &human(), "a", &p.x, "x again");
    assert_eq!(change(r, &next).deps, [source]);
    let e = refused(r, "a", None);
    assert_replay_refusal(&e, &[on_replay(next, source, replayed)]);
    let l = way_on(r, &e);
    assert_eq!(r.store().landing_of(&next).unwrap(), Some(l));

    // a subset whose new block sits under a doc that the replayed change created, which the
    // view's base does not hold: the parent rule does not ask for that change either
    let mut p = project();
    let r = &mut p.r;
    r.view_create(&human(), "a", None, true).unwrap();
    let made = write(
        r,
        &human(),
        "a",
        json!([
            {"op": "create", "type": "folder", "id": "$g", "fields": {"name": "more"}},
            {"op": "create", "type": "doc", "id": "$two", "parent": "$g", "fields": {"name": "two", "title": "Two", "doc_type": "page"}}
        ]),
    );
    let creator = h(&made.change);
    let replayed = replay_and_land(r, &[creator])[0];
    let two = made.created["$two"].clone();
    let child = h(&write(
        r,
        &human(),
        "a",
        json!([
            {"op": "update", "id": two, "fields": {"title": "Two again"}},
            {"op": "create", "type": "prose", "parent": two, "body": "Under two."}
        ]),
    )
    .change);
    assert_eq!(change(r, &child).deps, [creator]);
    let e = refused(r, "a", Some(&[child]));
    assert_replay_refusal(&e, &[on_replay(child, creator, replayed)]);
}
