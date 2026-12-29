//! scc6 (D-WDKWQ, D-0WWYR, D-QMZ92, D-H0BZN, D-8RGWW, D-DZDB7, D-R80JP, D-4XHPH, D-47HVF): the hub
//! side of a sync through the adapter. A hub checks the batch files of a push into a checked
//! quarantine bound to one snapshot, reads its chain facts and the prospective minimum rdy,
//! chooses a move and makes it through the store's one writer, which compares the expected tip or
//! head and checks the move's chain rule. It checks a stored landing with the pack and settings it
//! passes, and reads captured view heads. A project captures the render inputs of a tag and the
//! gate inputs of a push.
//!
//! The source projects are built with core calls and closed before an adapter handle opens a
//! store. Their format-4 batches come from the adapter's own export. Each core call that a reply
//! stands for is an oracle only.

use rdy_adapter::landing_check::{CheckInputs, LandingCheck};
use rdy_adapter::rendering::RenderInputs;
use rdy_adapter::stream::{ObjectKey, StreamPurpose};
use rdy_adapter::sync::{CanonMove, ChainFacts, CheckedQuarantine, Moved, RdyVersion, ViewRead};
use rdy_adapter::{Hash, RdyError, RepoId, Snapshot, StoreHandle};
use rdy_engine::redaction::RedactInput;
use rdy_engine::{Rdy, Scope, Session, SessionKind, WriteRequest};
use rdy_model::{Op, Provenance, Role};
use rdy_schema::{ArgValue, ModuleTest, RuleInput, RuleSeverity, RuleTestSpec};
use rdy_store::LandRequest;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};

/// The writer's clock of every move (pinned on the calling thread).
const AT: i64 = 1_763_164_800_000;

// ---------------------------------------------------------------------------------------------
// source projects (core)

fn session(role: Role) -> Session {
    Session {
        actor: if role == Role::Approver {
            "human:founder".into()
        } else {
            "agent:a".into()
        },
        run: None,
        role,
        kind: SessionKind::Human,
    }
}

fn write_in(r: &mut Rdy, view: &str, ops: Value) -> rdy_engine::WriteResult {
    r.write(
        &session(Role::Writer),
        WriteRequest {
            view: view.into(),
            ops: serde_json::from_value(ops).unwrap(),
            justification: None,
            message: "scc6".into(),
        },
    )
    .unwrap()
}

/// Proposes view `view` and lands it; returns the landing.
fn land(r: &mut Rdy, view: &str) -> Hash {
    let p = r
        .propose(&session(Role::Writer), view, view, Some("test summary"))
        .unwrap_or_else(|e| panic!("propose {view}: {e:#?}"));
    r.land(&session(Role::Approver), &p.id)
        .unwrap_or_else(|e| panic!("land {view}: {e:#?}"))
        .parse()
        .unwrap()
}

/// A doc with a section and one prose block, written in view `view`.
fn doc(r: &mut Rdy, view: &str, title: &str, body: &str) -> rdy_engine::WriteResult {
    write_in(
        r,
        view,
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"title": title, "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}},
            {"op": "create", "type": "prose", "id": "$p", "parent": "$s", "body": body}
        ]),
    )
}

fn tag(r: &mut Rdy, name: &str) -> Hash {
    r.tag(&session(Role::Approver), name, None, None).unwrap();
    r.store()
        .tags()
        .unwrap()
        .into_iter()
        .find(|(n, _, _)| n == name)
        .unwrap()
        .1
}

fn project(dir: &Path) -> Rdy {
    std::fs::create_dir_all(dir).unwrap();
    drop(Rdy::init(dir, "rdy-standard").unwrap());
    Rdy::open(dir).unwrap()
}

fn repo_of(r: &Rdy) -> RepoId {
    r.store().reader().repo_id().unwrap().unwrap()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let p = e.unwrap().path();
        let dest = to.join(p.file_name().unwrap());
        if p.is_dir() {
            copy_dir(&p, &dest);
        } else {
            std::fs::copy(&p, &dest).unwrap();
        }
    }
}

/// Removes every version of block `target` through the store's own landing path.
fn remove(r: &mut Rdy, target: &str) {
    let s = session(Role::Writer);
    let req = r
        .redact(
            &s,
            RedactInput {
                targets: vec![target.to_string()],
                reason_class: "secret".into(),
                reason: "a leaked code".into(),
                dry_run: false,
            },
        )
        .unwrap();
    assert!(req.redaction.is_some());
    let p = r.propose(&s, "work", "Remove the code", None).unwrap();
    let version: Hash = p.id.parse().unwrap();
    r.seal_open().unwrap();
    r.store_mut().set_held(false).unwrap();
    r.store_mut()
        .land_atomic(LandRequest {
            proposal: version,
            accept: None,
            approver: Provenance {
                actor: "human:t".into(),
                run: None,
                role: Role::Approver,
                at_ms: 1_000_000,
            },
            alt: None,
            relay: None,
            evidence: None,
            assessment: None,
        })
        .unwrap();
    r.store_mut().set_held(true).unwrap();
    r.invalidate();
}

// ---------------------------------------------------------------------------------------------
// the hub's side: adapter calls only

/// Writes the format-4 history of `purpose` at `root` (less `base`'s closure) of the project at
/// `dir` to `out`, through an adapter handle of the project.
fn export(dir: &Path, purpose: StreamPurpose, root: Hash, base: Option<Hash>, out: &Path) {
    let h = StoreHandle::open(dir).unwrap();
    let snap = h.snapshot().unwrap();
    let file = File::create(out).unwrap();
    snap.write_history(purpose, root, base, &BTreeSet::<ObjectKey>::new(), file)
        .unwrap();
    drop(snap);
    h.close().unwrap();
}

fn files(paths: &[&Path]) -> Vec<File> {
    paths.iter().map(|p| File::open(p).unwrap()).collect()
}

fn check(snap: &Snapshot, paths: &[&Path]) -> Result<CheckedQuarantine, RdyError> {
    snap.check_quarantine(&files(paths))
}

fn moved(tip: Hash) -> Moved {
    Moved::Moved { tip }
}

// ---------------------------------------------------------------------------------------------
// the oracle switch (D-ZNZZK "Tests"): with `overlay_check::both_paths` on for this thread, each
// read of a checked push runs on the overlay and on the scratch oracle, and the two must agree

/// Every `scc6_*`, `pql_*`, `pqt_*` and `hl1_*` scenario, for the overlay oracle test.
pub(crate) const SCENARIOS: &[(&str, fn())] = &[
    (
        "scc6_adapter_only_consumer_uses_all_moves",
        scc6_adapter_only_consumer_uses_all_moves,
    ),
    (
        "scc6_extend_from_a_held_chain_with_no_new_batches",
        scc6_extend_from_a_held_chain_with_no_new_batches,
    ),
    (
        "scc6_quarantine_check_and_move_share_expected_state",
        scc6_quarantine_check_and_move_share_expected_state,
    ),
    (
        "scc6_minimum_before_after_and_preview_agree",
        scc6_minimum_before_after_and_preview_agree,
    ),
    (
        "scc6_view_heads_are_captured_and_never_rebased",
        scc6_view_heads_are_captured_and_never_rebased,
    ),
    (
        "scc6_check_landing_uses_prev_pack_and_settings",
        scc6_check_landing_uses_prev_pack_and_settings,
    ),
    (
        "scc6_check_landing_refuses_over_limit_module_rules",
        scc6_check_landing_refuses_over_limit_module_rules,
    ),
    (
        "scc6_check_landing_of_a_quarantined_push_before_intake",
        scc6_check_landing_of_a_quarantined_push_before_intake,
    ),
    (
        "scc6_check_landing_of_a_push_onto_a_tagged_base",
        scc6_check_landing_of_a_push_onto_a_tagged_base,
    ),
    (
        "scc6_check_landing_ignores_views_and_reports_digest_match",
        scc6_check_landing_ignores_views_and_reports_digest_match,
    ),
    (
        "scc6_render_inputs_include_tag_disagreements",
        scc6_render_inputs_include_tag_disagreements,
    ),
    (
        "scc6_removal_invalidates_captured_check",
        scc6_removal_invalidates_captured_check,
    ),
    (
        "scc6_contract_reports_sync_capabilities",
        scc6_contract_reports_sync_capabilities,
    ),
    (
        "scc6_removal_history_push_moves_with_its_removal",
        scc6_removal_history_push_moves_with_its_removal,
    ),
    (
        "scc6_canon_moves_take_carried_tags",
        scc6_canon_moves_take_carried_tags,
    ),
    (
        "scc6_held_chain_tags_land_with_its_extend",
        scc6_held_chain_tags_land_with_its_extend,
    ),
    (
        "scc6_replayed_source_tag_lands_with_its_push",
        scc6_replayed_source_tag_lands_with_its_push,
    ),
    (
        "scc6_replayed_source_tag_with_a_held_name_is_refused",
        scc6_replayed_source_tag_with_a_held_name_is_refused,
    ),
    (
        "scc6_seed_takes_the_tag_of_an_attachment_landing",
        scc6_seed_takes_the_tag_of_an_attachment_landing,
    ),
    (
        "scc6_held_attachment_landing_tag_lands_with_its_extend",
        scc6_held_attachment_landing_tag_lands_with_its_extend,
    ),
    (
        "scc6_retained_removal_tag_lands_with_its_push",
        scc6_retained_removal_tag_lands_with_its_push,
    ),
    (
        "scc6_retained_removal_tag_with_a_held_name_is_refused",
        scc6_retained_removal_tag_with_a_held_name_is_refused,
    ),
    (
        "scc6_plain_push_after_a_take_names_no_retained_tag",
        scc6_plain_push_after_a_take_names_no_retained_tag,
    ),
    (
        "r7855_check_landing_passes_a_stable_decision_and_its_replay",
        r7855_check_landing_passes_a_stable_decision_and_its_replay,
    ),
    (
        "r7869_check_landing_passes_a_choosing_landing_and_its_replay",
        r7869_check_landing_passes_a_choosing_landing_and_its_replay,
    ),
    (
        "r7908_check_landing_passes_a_parked_choice_with_its_options",
        r7908_check_landing_passes_a_parked_choice_with_its_options,
    ),
    (
        "r7870_a_parked_landing_passes_the_hubs_check",
        r7870_a_parked_landing_passes_the_hubs_check,
    ),
    (
        "pql_pushed_reads_equal_the_stored_reads_after_the_move",
        pql_pushed_reads_equal_the_stored_reads_after_the_move,
    ),
    (
        "pql_pushed_landings_mix_stored_and_pushed",
        pql_pushed_landings_mix_stored_and_pushed,
    ),
    (
        "hl1_stored_head_check_reads_its_held_chain_landings",
        hl1_stored_head_check_reads_its_held_chain_landings,
    ),
    (
        "pqt_pushed_tags_are_the_new_versions_with_their_landings",
        pqt_pushed_tags_are_the_new_versions_with_their_landings,
    ),
    (
        "pqt_pushed_tags_empty_and_held_chain",
        pqt_pushed_tags_empty_and_held_chain,
    ),
    (
        "pqt_pushed_tags_refuse_a_moved_version_and_another_snapshot",
        pqt_pushed_tags_refuse_a_moved_version_and_another_snapshot,
    ),
];

/// `read`, a read of push `q`, on both paths when the switch is on.
fn read_pushed<T: PartialEq + std::fmt::Debug>(
    q: &CheckedQuarantine,
    read: impl Fn() -> Result<T, RdyError>,
) -> Result<T, RdyError> {
    if crate::overlay_check::both_paths() {
        crate::overlay_check::agree(q, read)
    } else {
        read()
    }
}

fn pushed_check(
    s: &Snapshot,
    q: &CheckedQuarantine,
    landing: Hash,
    inputs: &CheckInputs,
) -> Result<LandingCheck, RdyError> {
    read_pushed(q, || s.check_pushed_landing(q, landing, inputs))
}

fn tags_pushed(
    s: &Snapshot,
    q: &CheckedQuarantine,
) -> Result<Vec<(Hash, rdy_adapter::Tag)>, RdyError> {
    read_pushed(q, || s.pushed_tags(q))
}

fn landings_pushed(
    s: &Snapshot,
    q: &CheckedQuarantine,
    hashes: &[Hash],
) -> Result<Vec<rdy_adapter::history::LandingFacts>, RdyError> {
    read_pushed(q, || s.pushed_landings(q, hashes))
}

fn context_pushed(
    s: &Snapshot,
    q: &CheckedQuarantine,
    signature: &rdy_adapter::history::Signature,
) -> Result<rdy_adapter::signatures::CheckContext, RdyError> {
    read_pushed(q, || s.pushed_check_context(q, signature))
}

/// One world of pushes. Project P lands `p1` (view `w0`), then `p2` (view `w1`); Q, a copy of P
/// at `p1`, lands `q2` (a sibling of `p2`). P keeps an open view `draft` with work in flight
/// whose ops are `d1` and then `d2`.
struct World {
    dir: tempfile::TempDir,
    repo: RepoId,
    p1: Hash,
    p2: Hash,
    q2: Hash,
    d1: Hash,
    d2: Hash,
    draft_root: Hash,
    /// canon history of P at p1, of P at p2 less p1, and of Q at q2 less p1
    e1: PathBuf,
    e2: PathBuf,
    eq: PathBuf,
    /// view history of `draft` at d1, and at d2 less d1
    v1: PathBuf,
    v2: PathBuf,
}

impl World {
    fn p(&self) -> PathBuf {
        self.dir.path().join("p")
    }

    fn holder(&self, name: &str) -> StoreHandle {
        StoreHandle::create_holder(&self.dir.path().join(name), self.repo).unwrap()
    }
}

fn view_head_of(r: &Rdy, name: &str) -> Hash {
    r.store().reader().view_head(name).unwrap().unwrap().head
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let qd = dir.path().join("q");
    let mut p = project(&pd);
    let repo = repo_of(&p);
    doc(&mut p, "w0", "Canon", "The hub keeps one canon.");
    let p1 = land(&mut p, "w0");
    p.close().unwrap();
    copy_dir(&pd, &qd);
    let mut p = Rdy::open(&pd).unwrap();
    doc(&mut p, "draft", "Draft", "Work in flight.");
    let d1 = view_head_of(&p, "draft");
    let mut draft_root = d1;
    while let Some(prev) = p.store().reader().view_op(&draft_root).unwrap().prev {
        draft_root = prev;
    }
    doc(&mut p, "w1", "Extend", "The canon moves forward.");
    let p2 = land(&mut p, "w1");
    doc(&mut p, "draft", "Draft two", "More work in flight.");
    let d2 = view_head_of(&p, "draft");
    p.close().unwrap();
    let mut q = Rdy::open(&qd).unwrap();
    doc(&mut q, "w2", "Held", "A chain the hub holds beside canon.");
    let q2 = land(&mut q, "w2");
    q.close().unwrap();
    let at = |n: &str| dir.path().join(format!("{n}.rdysync"));
    let canon = StreamPurpose::CanonHistory;
    let view = StreamPurpose::ViewHistory;
    export(&pd, canon, p1, None, &at("e1"));
    export(&pd, canon, p2, Some(p1), &at("e2"));
    export(&qd, canon, q2, Some(p1), &at("eq"));
    export(&pd, view, d1, None, &at("v1"));
    export(&pd, view, d2, Some(d1), &at("v2"));
    World {
        repo,
        p1,
        p2,
        q2,
        d1,
        d2,
        draft_root,
        e1: at("e1"),
        e2: at("e2"),
        eq: at("eq"),
        v1: at("v1"),
        v2: at("v2"),
        dir,
    }
}

/// Seeds `h` with `p1` from a fresh snapshot.
fn seed(h: &StoreHandle, w: &World) {
    let snap = h.snapshot().unwrap();
    let c = check(&snap, &[&w.e1]).unwrap();
    assert_eq!(
        h.move_canon(&c, CanonMove::Seed, None).unwrap(),
        moved(w.p1)
    );
}

// ---------------------------------------------------------------------------------------------
// the moves

/// D-47HVF through the adapter alone: seed, extend, hold, set a view head and force, each from a
/// checked quarantine the hub made of the adapter's own format-4 batches, and each move's refs
/// read back from a new snapshot.
#[test]
fn scc6_adapter_only_consumer_uses_all_moves() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = world();
    let h = w.holder("hub");
    let empty = h.snapshot().unwrap();
    assert_eq!(empty.canon(), None);

    // seed: the facts name the push before any verdict
    let c1 = check(&empty, &[&w.e1]).unwrap();
    assert_eq!(c1.facts().repo_id, w.repo);
    assert_eq!(c1.facts().purpose, StreamPurpose::CanonHistory);
    assert_eq!(c1.facts().head, w.p1);
    assert!(c1.facts().view.is_none());
    assert!(!c1.facts().objects.is_empty());
    assert_eq!(
        empty.canon_chain(&c1).unwrap(),
        ChainFacts {
            head: None,
            entered: vec![w.p1],
            holds_expected: false,
            replaced: vec![],
        }
    );
    assert_eq!(
        h.move_canon(&c1, CanonMove::Seed, None).unwrap(),
        moved(w.p1)
    );

    // extend
    let s1 = h.snapshot().unwrap();
    assert_eq!(s1.canon(), Some(w.p1));
    let c2 = check(&s1, &[&w.e2]).unwrap();
    assert_eq!(
        s1.canon_chain(&c2).unwrap(),
        ChainFacts {
            head: Some(w.p1),
            entered: vec![w.p2],
            holds_expected: true,
            replaced: vec![],
        }
    );
    assert_eq!(
        h.move_canon(&c2, CanonMove::Extend, Some(w.p1)).unwrap(),
        moved(w.p2)
    );

    // hold: a sibling chain that holds p1 but not p2
    let s2 = h.snapshot().unwrap();
    assert_eq!(s2.canon(), Some(w.p2));
    let cq = check(&s2, &[&w.eq]).unwrap();
    assert_eq!(
        s2.canon_chain(&cq).unwrap(),
        ChainFacts {
            head: Some(w.p2),
            entered: vec![w.q2],
            holds_expected: false,
            replaced: vec![w.p2],
        }
    );
    assert_eq!(
        h.move_canon(&cq, CanonMove::Hold, Some(w.p2)).unwrap(),
        moved(w.q2)
    );
    assert_eq!(
        h.snapshot().unwrap().canon(),
        Some(w.p2),
        "a hold moves no canon"
    );

    // set view head: the facts name the pushed view and its root
    let s3 = h.snapshot().unwrap();
    let cv = check(&s3, &[&w.v1]).unwrap();
    assert_eq!(cv.facts().purpose, StreamPurpose::ViewHistory);
    let pushed = cv.facts().view.clone().expect("a view push names its view");
    assert_eq!((pushed.name.as_str(), pushed.root), ("draft", w.draft_root));
    assert!(s3.view_head("draft").unwrap().is_none());
    let set = CanonMove::SetViewHead {
        name: pushed.name.clone(),
        root: pushed.root,
    };
    assert_eq!(h.move_canon(&cv, set, None).unwrap(), moved(w.d1));
    let head = h.snapshot().unwrap().view_head("draft").unwrap().unwrap();
    assert_eq!((head.head, head.root), (w.d1, w.draft_root));

    // force: the held chain, with no new batch, replaces canon
    let s4 = h.snapshot().unwrap();
    let cf = s4.check_stored_head(w.q2).unwrap();
    assert!(cf.facts().objects.is_empty());
    assert_eq!(
        h.move_canon(&cf, CanonMove::Force, Some(w.p2)).unwrap(),
        moved(w.q2)
    );
    let s5 = h.snapshot().unwrap();
    assert_eq!(s5.canon(), Some(w.q2));
    // the replaced mark and the held head stay, as the store wrote them
    h.fsck().unwrap();
    drop((empty, c1, s1, c2, s2, cq, s3, cv, s4, cf, s5));
    h.close().unwrap();
    let raw = Rdy::open_holder(&w.dir.path().join("hub")).unwrap();
    let reader = raw.store().reader();
    assert!(
        reader
            .get_ref(&rdy_store::hub_canon::replaced_ref(&w.p2))
            .unwrap()
            .is_some()
    );
    assert!(
        reader
            .get_ref(&rdy_store::hub_canon::held_ref(&w.q2))
            .unwrap()
            .is_some()
    );
}

/// Ruling 2: a checked quarantine with no new batch names a head the holder stores (one a hold
/// kept). An extend from it checks the same chain rule and compare, and leaves `held/` as it is.
#[test]
fn scc6_extend_from_a_held_chain_with_no_new_batches() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = world();
    let h = w.holder("hub");
    seed(&h, &w);
    let s1 = h.snapshot().unwrap();
    let c2 = check(&s1, &[&w.e2]).unwrap();
    assert_eq!(
        h.move_canon(&c2, CanonMove::Hold, Some(w.p1)).unwrap(),
        moved(w.p2)
    );
    assert_eq!(h.snapshot().unwrap().canon(), Some(w.p1));

    // a stored head with no batch: a head the holder lacks is refused
    let s2 = h.snapshot().unwrap();
    let e = s2.check_stored_head(w.q2).unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e:#?}");
    let stored = s2.check_stored_head(w.p2).unwrap();
    assert!(stored.facts().objects.is_empty());
    // fix round 1: a push beside the held chain checks before any move, in a scratch holder that
    // takes canon and the held chain; the holder stores none of it
    let sibling = check(&s2, &[&w.eq]).unwrap();
    let inputs = inputs_of(&w.p());
    let want = oracle(&Rdy::open(&w.dir.path().join("q")).unwrap(), w.q2, &inputs);
    assert_eq!(pushed_check(&s2, &sibling, w.q2, &inputs).unwrap(), want);
    assert!(holds_none(&h, &sibling.facts().objects));
    drop(sibling);
    assert_eq!(stored.facts().head, w.p2);
    assert_eq!(
        s2.canon_chain(&stored).unwrap(),
        ChainFacts {
            head: Some(w.p1),
            entered: vec![w.p2],
            holds_expected: true,
            replaced: vec![],
        }
    );
    // the compare still holds: a wrong expected tip is behind, and nothing moves
    assert_eq!(
        h.move_canon(&stored, CanonMove::Extend, Some(w.p2))
            .unwrap(),
        Moved::Behind { tip: Some(w.p1) }
    );
    assert_eq!(
        h.move_canon(&stored, CanonMove::Extend, Some(w.p1))
            .unwrap(),
        moved(w.p2)
    );
    assert_eq!(h.snapshot().unwrap().canon(), Some(w.p2));
    drop((s1, c2, s2, stored));
    h.close().unwrap();
    let raw = Rdy::open_holder(&w.dir.path().join("hub")).unwrap();
    assert_eq!(
        raw.store()
            .reader()
            .get_ref(&rdy_store::hub_canon::held_ref(&w.p2))
            .unwrap(),
        Some(vec![]),
        "the held ref stays as it is"
    );
}

/// Two checked quarantines of one snapshot both expect `p1`. The first move wins; the second is
/// behind, writes nothing and names the tip it found. A chain rule that fails is E_BAD_INPUT with
/// D-47HVF's exact reason, and the hub's verdict cannot skip the compare.
#[test]
fn scc6_quarantine_check_and_move_share_expected_state() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = world();
    let h = w.holder("hub");
    seed(&h, &w);
    let s1 = h.snapshot().unwrap();
    let a = check(&s1, &[&w.e2]).unwrap();
    let b = check(&s1, &[&w.eq]).unwrap();
    // both read the same captured tip before the verdict
    assert_eq!(s1.canon_chain(&a).unwrap().head, Some(w.p1));
    assert_eq!(s1.canon_chain(&b).unwrap().head, Some(w.p1));
    assert_eq!(
        h.move_canon(&a, CanonMove::Extend, Some(w.p1)).unwrap(),
        moved(w.p2)
    );
    let before = h.snapshot().unwrap();
    assert_eq!(
        h.move_canon(&b, CanonMove::Extend, Some(w.p1)).unwrap(),
        Moved::Behind { tip: Some(w.p2) }
    );
    // nothing was written: the store's log end and refs are as they were
    let after = h.snapshot().unwrap();
    assert_eq!(after.canon(), Some(w.p2));
    assert!(
        !after
            .has_objects(&[ObjectKey {
                kind: rdy_store::kinds::LANDING,
                hash: w.q2
            }])
            .unwrap()[0]
            .present
    );
    assert_eq!(before.canon(), after.canon());
    // the captured snapshot still reads its own tip
    assert_eq!(s1.canon_chain(&b).unwrap().head, Some(w.p1));
    // the compare holds, the chain rule does not: D-47HVF's reason, nothing written
    let e = h.move_canon(&b, CanonMove::Extend, Some(w.p2)).unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT");
    assert_eq!(e.message, rdy_store::hub_canon::extend_reason(&w.p2));
    let e = h.move_canon(&a, CanonMove::Force, Some(w.p2)).unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT");
    assert_eq!(e.message, rdy_store::hub_canon::force_reason(&w.p2));
    assert_eq!(h.snapshot().unwrap().canon(), Some(w.p2));
    // a quarantine is read on the snapshot that checked it
    let e = after.canon_chain(&b).unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e:#?}");
    // a push of another repo is refused with the stream check's own error
    let other = tempfile::tempdir().unwrap();
    let mut r = project(other.path());
    doc(&mut r, "w0", "Other", "Another repo.");
    let o1 = land(&mut r, "w0");
    r.close().unwrap();
    let ofile = other.path().join("o1.rdysync");
    export(other.path(), StreamPurpose::CanonHistory, o1, None, &ofile);
    let e = check(&after, &[&ofile]).unwrap_err();
    assert_eq!(e.code, "E_REPO_MISMATCH", "{e:#?}");
    // two files of one push must name one root
    let e = check(&after, &[&w.e2, &w.eq]).unwrap_err();
    assert_eq!(e.code, "E_BAD_RECORD", "{e:#?}");
    assert!(e.message.contains("batch header differs"), "{e:#?}");
    h.close().unwrap();
}

/// D-4XHPH: the minimum rdy before and after a move, and the preview the checked quarantine gives
/// before the verdict, agree with what a snapshot reads after the move.
#[test]
fn scc6_minimum_before_after_and_preview_agree() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = world();
    let h = w.holder("hub");
    let s0 = h.snapshot().unwrap();
    let c1 = check(&s0, &[&w.e1]).unwrap();
    let hub_canon = RdyVersion::parse(rdy_store::format::HUB_CANON_REQUIRED_RDY).unwrap();
    assert_eq!(c1.facts().min_rdy_before, s0.min_rdy());
    // the after minimum is the larger of the two: a new holder's baseline names dedup_spans
    // (0.59.0), above hub_canon's minimum
    assert_eq!(c1.facts().min_rdy_after, s0.min_rdy().max(Some(hub_canon)));
    assert_eq!(
        h.move_canon(&c1, CanonMove::Seed, None).unwrap(),
        moved(w.p1)
    );
    // the snapshot taken before keeps its own minimum; a new one reads the preview
    assert_eq!(s0.min_rdy(), c1.facts().min_rdy_before);
    let s1 = h.snapshot().unwrap();
    assert_eq!(s1.min_rdy(), c1.facts().min_rdy_after);
    // a later push raises nothing more
    let c2 = check(&s1, &[&w.e2]).unwrap();
    assert_eq!(c2.facts().min_rdy_before, s1.min_rdy());
    assert_eq!(c2.facts().min_rdy_after, s1.min_rdy());
    // a compare that fails writes nothing and moves no minimum
    assert_eq!(
        h.move_canon(&c2, CanonMove::Extend, Some(w.p2)).unwrap(),
        Moved::Behind { tip: Some(w.p1) }
    );
    assert_eq!(h.snapshot().unwrap().min_rdy(), s1.min_rdy());
    h.close().unwrap();
}

/// D-4E32E, D-47HVF: a holder's view heads are captured with the snapshot's refs and log
/// position, have no owner and no pin, and keep the base they were pushed with when canon
/// moves: the holder rebases nothing.
#[test]
fn scc6_view_heads_are_captured_and_never_rebased() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = world();
    let h = w.holder("hub");
    seed(&h, &w);
    let s1 = h.snapshot().unwrap();
    let cv = check(&s1, &[&w.v1]).unwrap();
    let pushed = cv.facts().view.clone().unwrap();
    let set = |name: &str, root: Hash| CanonMove::SetViewHead {
        name: name.into(),
        root,
    };
    assert_eq!(
        h.move_canon(&cv, set(&pushed.name, pushed.root), None)
            .unwrap(),
        moved(w.d1)
    );
    let s2 = h.snapshot().unwrap();
    let first: ViewRead = s2.view_head("draft").unwrap().unwrap();
    assert_eq!(first.name, "draft");
    assert_eq!(first.root, w.draft_root);
    assert_eq!(first.head, w.d1);
    assert_eq!(first.base, Some(w.p1));
    assert_eq!(first.owner, None);
    assert!(!first.pinned);
    assert!(!first.closed);
    assert!(first.len > 0);
    assert_eq!(s2.view_heads().unwrap(), vec![first.clone()]);
    // canon moves; the view keeps its base
    let c2 = check(&s2, &[&w.e2]).unwrap();
    assert_eq!(
        h.move_canon(&c2, CanonMove::Extend, Some(w.p1)).unwrap(),
        moved(w.p2)
    );
    let s3 = h.snapshot().unwrap();
    assert_eq!(s3.view_head("draft").unwrap().unwrap(), first);
    // the view moves on; the older snapshots keep the head they captured
    let cv2 = check(&s3, &[&w.v2]).unwrap();
    // a wrong root is refused with D-47HVF's reason
    let e = h
        .move_canon(&cv2, set("draft", w.d1), Some(w.d1))
        .unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT");
    assert_eq!(
        h.move_canon(&cv2, set("draft", w.draft_root), Some(w.p1))
            .unwrap(),
        Moved::Behind { tip: Some(w.d1) }
    );
    assert_eq!(
        h.move_canon(&cv2, set("draft", w.draft_root), Some(w.d1))
            .unwrap(),
        moved(w.d2)
    );
    let s4 = h.snapshot().unwrap();
    let second = s4.view_head("draft").unwrap().unwrap();
    assert_eq!((second.head, second.root), (w.d2, w.draft_root));
    assert_eq!((second.owner.clone(), second.pinned), (None, false));
    let pushed_base = second.base;
    assert_eq!(s2.view_head("draft").unwrap().unwrap().head, w.d1);
    assert_eq!(s3.view_heads().unwrap(), vec![first]);
    assert_eq!(s4.view_heads().unwrap(), vec![second]);
    assert!(s4.view_head("other").unwrap().is_none());
    h.close().unwrap();

    // a project's view read keeps its owner and pin, as its head holds them
    let p = StoreHandle::open(&w.p()).unwrap();
    let snap = p.snapshot().unwrap();
    let draft = snap.view_head("draft").unwrap().unwrap();
    assert_eq!((draft.head, draft.root), (w.d2, w.draft_root));
    assert!(draft.owner.is_some());
    // the hub's base is the one the pushed chain gives, as the project's own head reads it
    assert_eq!(pushed_base, draft.base, "the holder rebases no view");
    drop(snap);
    p.close().unwrap();
}

// ---------------------------------------------------------------------------------------------
// the landing check

/// A pack with one rule on claims, `ok-claims`, of `severity`.
fn pack(severity: &str) -> String {
    format!(
        "\
name: scc6
version: \"1\"
extends: rdy-standard
block_types:
  claim:
    prefix: c
    traits: [normative, describes]
    body: required
    fields:
      ok: {{ kind: bool }}
rules:
  - name: ok-claims
    select: type = claim
    require: fields.ok = true
    severity: {severity}
    message: ok-claims message
    fix: ok-claims fix
"
    )
}

fn use_pack(dir: &Path, severity: &str) {
    std::fs::write(dir.join(".rdy/packs/scc6.yaml"), pack(severity)).unwrap();
    std::fs::write(dir.join(".rdy.yaml"), "pack: scc6\n").unwrap();
}

/// A project on the advisory pack whose second landing `l2` puts a claim that fails `ok-claims`;
/// the gate inputs of the advisory and of the blocking pack, captured through the adapter.
struct Checked {
    dir: tempfile::TempDir,
    l1: Hash,
    l2: Hash,
    claim: String,
    advisory: CheckInputs,
    blocking: CheckInputs,
}

fn inputs_of(dir: &Path) -> CheckInputs {
    let h = StoreHandle::open(dir).unwrap();
    let inputs = h.snapshot().unwrap().capture_gate_inputs().unwrap();
    h.close().unwrap();
    inputs
}

/// Writes `ops` into view `view` with an editorial justification, briefed when the write
/// touches stable content.
fn write_j(r: &mut Rdy, view: &str, ops: Value) -> rdy_engine::WriteResult {
    let req = || WriteRequest {
        view: view.into(),
        ops: serde_json::from_value(ops.clone()).unwrap(),
        justification: Some(rdy_model::Justification::Editorial {
            class: rdy_model::EditorialClass::Typo,
            reason: "typo".into(),
        }),
        message: "scc6".into(),
    };
    match r.write_briefed(&session(Role::Writer), req(), None) {
        Err(e) if e.code == "E_BRIEF_REQUIRED" || e.code == "E_BRIEF_STALE" => {
            let e = rdy_engine::brief::expand_error(e, &r.read(), view, &r.briefs(), None);
            let token = e.briefing.as_ref().unwrap()["base"]["token"]
                .as_str()
                .unwrap()
                .to_string();
            r.write_briefed(&session(Role::Writer), req(), Some(token))
                .unwrap()
        }
        other => other.unwrap(),
    }
}

/// Answers each open item of view `view`'s change plan that readiness gates: each tension item
/// `confirm`, each non-code item on stable content by its first allowed act.
fn answer_items(r: &mut Rdy, view: &str) {
    use rdy_engine::plan::api::{ItemState, PlanAnswerInput, PlanRow};
    use rdy_engine::plan::compute::allowed_acts;
    use rdy_model::{PlanAct, PlanKind};
    let Ok(reply) = r.read().view_plan(view) else {
        return;
    };
    let inputs: Vec<PlanAnswerInput> = reply
        .items
        .iter()
        .filter_map(|row| {
            let PlanRow::Live(i) = row else { return None };
            if i.state != ItemState::Open {
                return None;
            }
            let act = match i.kind {
                PlanKind::Tension => PlanAct::Confirm,
                PlanKind::UpdateImplementation => return None,
                kind if i.stable => *allowed_acts(kind).first()?,
                _ => return None,
            };
            Some(PlanAnswerInput {
                item: i.id.clone(),
                act,
                reason: Some("test: checked".into()),
            })
        })
        .collect();
    if !inputs.is_empty() {
        r.answer_plan(&session(Role::Writer), view, &inputs)
            .unwrap();
    }
}

/// Answers `view`'s open items, then proposes and lands it.
fn land_stable(r: &mut Rdy, view: &str) -> Hash {
    answer_items(r, view);
    land(r, view)
}

fn checked() -> Checked {
    let dir = tempfile::tempdir().unwrap();
    let r = project(dir.path());
    r.close().unwrap();
    use_pack(dir.path(), "advisory");
    let mut r = Rdy::open(dir.path()).unwrap();
    let w = write_j(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview", "lifecycle": "stable"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}}
        ]),
    );
    let l1 = land_stable(&mut r, "seed");
    let c = write_j(
        &mut r,
        "a",
        json!([{"op": "create", "type": "claim", "id": "$c", "parent": w.created["$s"], "body": "C holds.", "fields": {"ok": false}}]),
    );
    let l2 = land_stable(&mut r, "a");
    r.close().unwrap();
    let advisory = inputs_of(dir.path());
    use_pack(dir.path(), "blocking");
    let blocking = inputs_of(dir.path());
    use_pack(dir.path(), "advisory");
    Checked {
        l1,
        l2,
        claim: c.created["$c"].clone(),
        advisory,
        blocking,
        dir,
    }
}

/// Confirms every exception card the approver sees.
fn confirm_exceptions(r: &mut Rdy) {
    use rdy_engine::answer::AnswerRequest;
    use rdy_engine::answer::relay::RelayInput;
    use rdy_engine::pending::{CARD_MAX_TOKENS, ItemKind, PendingQuery};
    let approver = session(Role::Approver);
    let queue = r
        .read()
        .pending(&PendingQuery {
            person: approver.actor.clone(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .unwrap();
    for item in queue.items.iter().filter(|i| i.kind == ItemKind::Confirm) {
        r.answer(
            &approver,
            &approver.actor,
            AnswerRequest {
                r#ref: item.r#ref.clone(),
                option: "confirm".into(),
                card_hash: None,
                note: None,
                relay: RelayInput::default(),
                brief: None,
            },
        )
        .unwrap();
    }
}

/// FAC-1231: the acceptance change rdy writes for a decision in a stable doc records no
/// briefing. The landing that made it passes the check, and so does its replay by a pull, in the
/// project and as a push that a holder checks.
#[test]
fn r7855_check_landing_passes_a_stable_decision_and_its_replay() {
    use rdy_engine::sync_fetch::{self, HubState};
    use rdy_engine::sync_replay::{self, PULLED, PullRequest};
    use rdy_store::sync_state::{SyncCanon, SyncStep};
    use rdy_store::take_batch::FetchTarget;
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let (pd, ld) = (dir.path().join("p"), dir.path().join("l"));
    let at = |name: &str| dir.path().join(name);
    let canon = StreamPurpose::CanonHistory;
    let mut p = project(&pd);
    let repo = repo_of(&p);
    let w = write_j(
        &mut p,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview", "lifecycle": "stable"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}}
        ]),
    );
    let section = w.created["$s"].clone();
    land_stable(&mut p, "seed");
    write_j(
        &mut p,
        "a",
        json!([{"op": "create", "type": "claim", "parent": section, "body": "C holds."}]),
    );
    let base = land_stable(&mut p, "a");
    p.close().unwrap();
    copy_dir(&pd, &ld);

    let mut p = Rdy::open(&pd).unwrap();
    doc(&mut p, "other", "Other", "The hub moved.");
    let tip = land(&mut p, "other");
    p.close().unwrap();

    let mut l = Rdy::open(&ld).unwrap();
    l.store_mut()
        .write_sync(
            "origin",
            vec![SyncStep::Canon(SyncCanon {
                repo_id: repo,
                url: HUB_URL.into(),
                fetched: Some(base),
                applied: Some(base),
                held: None,
            })],
        )
        .unwrap();
    write_j(
        &mut l,
        "dec",
        json!([{"op": "create", "type": "decision", "parent": section,
            "fields": {"statement": "Finance approves refunds", "status": "proposed"}}]),
    );
    answer_items(&mut l, "dec");
    let proposed = l
        .propose(&session(Role::Writer), "dec", "dec", Some("test summary"))
        .unwrap();
    confirm_exceptions(&mut l);
    let source: Hash = l
        .land(&session(Role::Approver), &proposed.id)
        .unwrap()
        .parse()
        .unwrap();

    // the decision landing, while canon holds it
    l.close().unwrap();
    let inputs = inputs_of(&ld);
    let h = StoreHandle::open(&ld).unwrap();
    let local = h
        .snapshot()
        .unwrap()
        .check_landing(source, &inputs)
        .unwrap();
    assert!(local.pass, "{local:#?}");
    h.close().unwrap();
    let mut l = Rdy::open(&ld).unwrap();

    export(&pd, canon, tip, Some(base), &at("fetch"));
    let target = FetchTarget {
        remote: "origin".into(),
        url: HUB_URL.into(),
        purpose: canon,
        root: tip,
        view: None,
    };
    sync_fetch::fetch(&mut l, &files(&[&at("fetch")]), &target).unwrap();
    let puller = Session {
        actor: "human:puller".into(),
        run: None,
        role: Role::Writer,
        kind: SessionKind::Human,
    };
    let out = sync_replay::pull(
        &mut l,
        &puller,
        &PullRequest {
            remote: "origin".into(),
            hub: HubState {
                repo_id: Some(repo),
                canon: Some(tip),
            },
            take: false,
            strict: false,
        },
    )
    .unwrap();
    assert_eq!(out.status, PULLED, "{out:?}");
    let replay = l.store().reader().canon_head().unwrap().unwrap();
    l.close().unwrap();
    export(&ld, canon, replay, Some(tip), &at("push"));

    let h = StoreHandle::open(&ld).unwrap();
    let local = h
        .snapshot()
        .unwrap()
        .check_landing(replay, &inputs)
        .unwrap();
    assert!(local.pass, "{local:#?}");
    h.close().unwrap();

    export(&pd, canon, tip, None, &at("hub"));
    let hub = StoreHandle::create_holder(&at("holder"), repo).unwrap();
    let s0 = hub.snapshot().unwrap();
    let seed = check(&s0, &[&at("hub")]).unwrap();
    assert_eq!(
        hub.move_canon(&seed, CanonMove::Seed, None).unwrap(),
        moved(tip)
    );
    let s1 = hub.snapshot().unwrap();
    let q = check(&s1, &[&at("push")]).unwrap();
    let pushed = pushed_check(&s1, &q, replay, &inputs).unwrap();
    assert!(pushed.pass, "{pushed:#?}");
    assert_eq!(
        hub.move_canon(&q, CanonMove::Extend, Some(tip)).unwrap(),
        moved(replay)
    );
    let held = hub.snapshot().unwrap();
    assert!(held.check_landing(replay, &inputs).unwrap().pass);
}

/// A project `l`, copied from hub project `p` at `base`, that lands a choosing landing `source`
/// while `p` moves to `tip`; the batches `original`, `base` and `hub` hold their histories.
struct ChoosingPush {
    dir: tempfile::TempDir,
    repo: RepoId,
    base: Hash,
    tip: Hash,
    source: Hash,
    inputs: CheckInputs,
}

fn choosing_push() -> ChoosingPush {
    use rdy_engine::alt::{AltMemberInput, AltPick};
    use rdy_store::sync_state::{SyncCanon, SyncStep};
    let dir = tempfile::tempdir().unwrap();
    let (pd, ld) = (dir.path().join("p"), dir.path().join("l"));
    let at = |name: &str| dir.path().join(name);
    let canon = StreamPurpose::CanonHistory;
    let mut p = project(&pd);
    let repo = repo_of(&p);
    let w = write_j(
        &mut p,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview", "lifecycle": "stable"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}}
        ]),
    );
    let section = w.created["$s"].clone();
    land_stable(&mut p, "seed");
    write_j(
        &mut p,
        "a",
        json!([{"op": "create", "type": "question", "id": "$q", "parent": section, "fields": {"prompt": "Who approves?"}}]),
    );
    let base = land_stable(&mut p, "a");
    let question = p
        .read()
        .materialized(&Scope::Canon)
        .unwrap()
        .iter()
        .find(|b| b.block_type == "question")
        .unwrap()
        .id
        .to_string();
    p.close().unwrap();
    copy_dir(&pd, &ld);

    let mut p = Rdy::open(&pd).unwrap();
    doc(&mut p, "other", "Other", "The hub moved.");
    let tip = land(&mut p, "other");
    p.close().unwrap();

    let mut l = Rdy::open(&ld).unwrap();
    l.store_mut()
        .write_sync(
            "origin",
            vec![SyncStep::Canon(SyncCanon {
                repo_id: repo,
                url: HUB_URL.into(),
                fetched: Some(base),
                applied: Some(base),
                held: None,
            })],
        )
        .unwrap();
    for view in ["x", "y"] {
        write_j(
            &mut l,
            view,
            json!([{"op": "create", "type": "claim", "parent": section, "body": format!("alt {view}")}]),
        );
    }
    let members = [("first", "x"), ("second", "y")].map(|(label, view)| AltMemberInput {
        label: label.into(),
        view: view.into(),
    });
    let set = l
        .alt_create(
            &session(Role::Writer),
            "Approver",
            Some(&question),
            &members,
        )
        .unwrap()
        .id;
    write_j(
        &mut l,
        "x",
        json!([{"op": "create", "type": "decision", "parent": section,
            "fields": {"statement": "Finance approves refunds", "status": "proposed", "needs_content": false},
            "links": {"answers": [question]}}]),
    );
    answer_items(&mut l, "x");
    let pick = AltPick {
        set,
        chosen: "first".into(),
    };
    let proposed = l
        .propose_with(
            &session(Role::Writer),
            "x",
            "x",
            None,
            Some("test summary"),
            Some(&pick),
        )
        .unwrap();
    confirm_exceptions(&mut l);
    let source: Hash = l
        .land(&session(Role::Approver), &proposed.id)
        .unwrap()
        .parse()
        .unwrap();
    l.close().unwrap();
    let inputs = inputs_of(&ld);
    export(&ld, canon, source, Some(base), &at("original"));
    export(&pd, canon, base, None, &at("base"));
    export(&pd, canon, tip, None, &at("hub"));
    ChoosingPush {
        dir,
        repo,
        base,
        tip,
        source,
        inputs,
    }
}

impl ChoosingPush {
    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Local fetches the hub's canon at `tip` and pulls; returns what the pull did.
    fn pull(&self, strict: bool) -> rdy_engine::sync_replay::PullOutcome {
        use rdy_engine::sync_fetch::{self, HubState};
        use rdy_engine::sync_replay::{self, PullRequest};
        use rdy_store::take_batch::FetchTarget;
        let canon = StreamPurpose::CanonHistory;
        let mut l = Rdy::open(&self.at("l")).unwrap();
        export(
            &self.at("p"),
            canon,
            self.tip,
            Some(self.base),
            &self.at("fetch"),
        );
        let target = FetchTarget {
            remote: "origin".into(),
            url: HUB_URL.into(),
            purpose: canon,
            root: self.tip,
            view: None,
        };
        sync_fetch::fetch(&mut l, &files(&[&self.at("fetch")]), &target).unwrap();
        let out = sync_replay::pull(
            &mut l,
            &puller(),
            &PullRequest {
                remote: "origin".into(),
                hub: HubState {
                    repo_id: Some(self.repo),
                    canon: Some(self.tip),
                },
                take: false,
                strict,
            },
        )
        .unwrap();
        l.close().unwrap();
        out
    }

    /// A holder `holder`, seeded from `batch` at `seed_at`, checks the push `name` of
    /// `landing`, moves to it and checks it again.
    fn pushed(&self, holder: &str, batch: &str, seed_at: Hash, name: &str, landing: Hash) {
        let hub = StoreHandle::create_holder(&self.at(holder), self.repo).unwrap();
        let seed = check(&hub.snapshot().unwrap(), &[&self.at(batch)]).unwrap();
        assert_eq!(
            hub.move_canon(&seed, CanonMove::Seed, None).unwrap(),
            moved(seed_at)
        );
        drop(seed);
        let s = hub.snapshot().unwrap();
        let q = check(&s, &[&self.at(name)]).unwrap();
        let got = pushed_check(&s, &q, landing, &self.inputs).unwrap();
        assert!(got.pass, "{name}: {got:#?}");
        hub.move_canon(&q, CanonMove::Extend, Some(seed_at))
            .unwrap();
        assert!(
            hub.snapshot()
                .unwrap()
                .check_landing(landing, &self.inputs)
                .unwrap()
                .pass
        );
        drop((q, s));
        hub.close().unwrap();
        let raw = Rdy::open_holder(&self.at(holder)).unwrap();
        assert!(
            raw.store()
                .reader()
                .refs_with_prefix("alt/")
                .unwrap()
                .is_empty()
        );
    }
}

fn puller() -> Session {
    Session {
        actor: "human:puller".into(),
        run: None,
        role: Role::Writer,
        kind: SessionKind::Human,
    }
}

/// FAC-1245: a landing that chose an alternative passes the check in the project and as a push
/// that a holder checks, with the set's first version and no `alt/` ref; so does its replay.
#[test]
fn r7869_check_landing_passes_a_choosing_landing_and_its_replay() {
    use rdy_engine::sync_replay::PULLED;
    let _clock = rdy_engine::pin_clock(AT);
    let w = choosing_push();
    let canon = StreamPurpose::CanonHistory;
    // the original landing, pushed with no pull at all
    w.pushed("holder-original", "base", w.base, "original", w.source);

    // the decision landing, while canon holds it
    let h = StoreHandle::open(&w.at("l")).unwrap();
    let local = h
        .snapshot()
        .unwrap()
        .check_landing(w.source, &w.inputs)
        .unwrap();
    assert!(local.pass, "{local:#?}");
    h.close().unwrap();

    let out = w.pull(false);
    assert_eq!(out.status, PULLED, "{out:?}");
    let l = Rdy::open(&w.at("l")).unwrap();
    let replay = l.store().reader().canon_head().unwrap().unwrap();
    l.close().unwrap();
    export(&w.at("l"), canon, replay, Some(w.tip), &w.at("push"));
    w.pushed("holder-replay", "hub", w.tip, "push", replay);
}

/// FAC-1497 (D-QSQ1Y): the choosing landing parks, and the view's landing writes the "not
/// chosen" options again. A holder takes its push: the acceptance change holds them, the check
/// passes before and after canon moves, and no hub or push change is needed.
#[test]
fn r7908_check_landing_passes_a_parked_choice_with_its_options() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = choosing_push();
    let out = w.pull(true);
    assert_eq!(out.view.as_deref(), Some("pull-1"), "{out:?}");
    let ld = w.at("l");
    let mut l = Rdy::open(&ld).unwrap();
    answer_items(&mut l, "pull-1");
    let proposed = l
        .propose(&puller(), "pull-1", "pull", Some("test summary"))
        .unwrap();
    assert!(proposed.ready, "{:#?}", proposed.issues);
    confirm_exceptions(&mut l);
    let landed: Hash = l
        .land(&session(Role::Approver), &proposed.id)
        .unwrap()
        .parse()
        .unwrap();
    let reader = l.store().reader();
    let record = reader.landing(&landed).unwrap();
    let acceptance = reader.change(record.changes.last().unwrap()).unwrap();
    let entries: Vec<String> = acceptance
        .ops
        .iter()
        .filter_map(|op| match op {
            Op::Update { block, .. } => block.fields.get("options"),
            _ => None,
        })
        .map(|v| format!("{v:?}"))
        .collect();
    assert!(
        entries.len() == 1 && entries[0].contains("/y, not chosen)"),
        "{acceptance:#?}"
    );
    drop(reader);
    l.close().unwrap();
    export(
        &ld,
        StreamPurpose::CanonHistory,
        landed,
        Some(w.tip),
        &w.at("view"),
    );
    w.pushed("holder-view", "hub", w.tip, "view", landed);
}

/// FAC-1317: a project replays a local rewording onto hub canon, rewords the same paragraph
/// again and pushes. The holder takes the push and passes its own check, whichever of the source
/// change and its replay has the smaller hash.
#[test]
fn fac1317_a_push_of_an_edit_after_a_replay_passes_the_holder_check() {
    use rdy_engine::sync_fetch::{self, HubState};
    use rdy_engine::sync_replay::{self, PULLED, PullRequest};
    use rdy_store::sync_state::{SyncCanon, SyncStep};
    use rdy_store::take_batch::FetchTarget;
    let _clock = rdy_engine::pin_clock(AT);
    let canon = StreamPurpose::CanonHistory;
    let mut seen = [false; 2];
    for i in 0..64 {
        let dir = tempfile::tempdir().unwrap();
        let (pd, ld) = (dir.path().join("p"), dir.path().join("l"));
        let at = |name: &str| dir.path().join(name);
        let mut p = project(&pd);
        let repo = repo_of(&p);
        let w = doc(&mut p, "w0", "Canon", "The hub keeps one canon.");
        let prose = w.created["$p"].clone();
        let base = land(&mut p, "w0");
        p.close().unwrap();
        copy_dir(&pd, &ld);
        let mut p = Rdy::open(&pd).unwrap();
        doc(&mut p, "other", "Other", "The hub moved.");
        let tip = land(&mut p, "other");
        p.close().unwrap();

        let mut l = Rdy::open(&ld).unwrap();
        l.store_mut()
            .write_sync(
                "origin",
                vec![SyncStep::Canon(SyncCanon {
                    repo_id: repo,
                    url: HUB_URL.into(),
                    fetched: Some(base),
                    applied: Some(base),
                    held: None,
                })],
            )
            .unwrap();
        let reword = |body: String| json!([{"op": "update", "id": prose, "body": body}]);
        let change_of =
            |l: &Rdy, landing: Hash| l.store().reader().landing(&landing).unwrap().changes[0];
        write_j(&mut l, "local", reword(format!("local {i}")));
        let landing = land(&mut l, "local");
        let source = change_of(&l, landing);
        export(&pd, canon, tip, Some(base), &at("fetch"));
        let target = FetchTarget {
            remote: "origin".into(),
            url: HUB_URL.into(),
            purpose: canon,
            root: tip,
            view: None,
        };
        sync_fetch::fetch(&mut l, &files(&[&at("fetch")]), &target).unwrap();
        let puller = Session {
            actor: "human:puller".into(),
            run: None,
            role: Role::Writer,
            kind: SessionKind::Human,
        };
        let out = sync_replay::pull(
            &mut l,
            &puller,
            &PullRequest {
                remote: "origin".into(),
                hub: HubState {
                    repo_id: Some(repo),
                    canon: Some(tip),
                },
                take: false,
                strict: false,
            },
        )
        .unwrap();
        assert_eq!(out.status, PULLED, "{out:?}");
        let replayed = l.store().reader().canon_head().unwrap().unwrap();
        let replay = change_of(&l, replayed);
        write_j(&mut l, "local", reword("reworded again".into()));
        let head = land(&mut l, "local");
        l.close().unwrap();

        export(&pd, canon, tip, None, &at("hub"));
        export(&ld, canon, head, Some(tip), &at("push"));
        let hub = StoreHandle::create_holder(&at("holder"), repo).unwrap();
        let seed = check(&hub.snapshot().unwrap(), &[&at("hub")]).unwrap();
        assert_eq!(
            hub.move_canon(&seed, CanonMove::Seed, None).unwrap(),
            moved(tip)
        );
        drop(seed);
        let s = hub.snapshot().unwrap();
        let q = check(&s, &[&at("push")])
            .unwrap_or_else(|e| panic!("source {source}, replay {replay}: {e:#?}"));
        assert_eq!(
            hub.move_canon(&q, CanonMove::Extend, Some(tip)).unwrap(),
            moved(head)
        );
        drop((q, s));
        hub.close().unwrap();
        let raw = Rdy::open_holder(&at("holder")).unwrap();
        raw.store()
            .reader()
            .check_holder()
            .unwrap_or_else(|e| panic!("source {source}, replay {replay}: {e}"));
        seen[usize::from(source < replay)] = true;
        if seen == [true; 2] {
            return;
        }
    }
    panic!(
        "64 tries never gave both hash orders: source smaller {}, source larger {}",
        seen[1], seen[0]
    );
}

/// A project `l` with one unpushed landing `source`, which accepted a decision in a stable
/// doc, and a hub `p` that moved to `tip`.
struct Parked {
    dir: tempfile::TempDir,
    repo: RepoId,
    base: Hash,
    tip: Hash,
    source: Hash,
    local: Rdy,
    inputs: CheckInputs,
}

fn parked_setup() -> Parked {
    use rdy_store::sync_state::{SyncCanon, SyncStep};
    let dir = tempfile::tempdir().unwrap();
    let (pd, ld) = (dir.path().join("p"), dir.path().join("l"));
    let mut p = project(&pd);
    let repo = repo_of(&p);
    let w = write_j(
        &mut p,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview", "lifecycle": "stable"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}}
        ]),
    );
    let section = w.created["$s"].clone();
    land_stable(&mut p, "seed");
    write_j(
        &mut p,
        "a",
        json!([{"op": "create", "type": "claim", "parent": section, "body": "C holds."}]),
    );
    let base = land_stable(&mut p, "a");
    p.close().unwrap();
    copy_dir(&pd, &ld);

    let mut p = Rdy::open(&pd).unwrap();
    doc(&mut p, "other", "Other", "The hub moved.");
    let tip = land(&mut p, "other");
    p.close().unwrap();

    let mut l = Rdy::open(&ld).unwrap();
    l.store_mut()
        .write_sync(
            "origin",
            vec![SyncStep::Canon(SyncCanon {
                repo_id: repo,
                url: HUB_URL.into(),
                fetched: Some(base),
                applied: Some(base),
                held: None,
            })],
        )
        .unwrap();
    write_j(
        &mut l,
        "dec",
        json!([{"op": "create", "type": "decision", "parent": section,
            "fields": {"statement": "Finance approves refunds", "status": "proposed"}}]),
    );
    answer_items(&mut l, "dec");
    let proposed = l
        .propose(&session(Role::Writer), "dec", "dec", Some("test summary"))
        .unwrap();
    confirm_exceptions(&mut l);
    let source: Hash = l
        .land(&session(Role::Approver), &proposed.id)
        .unwrap()
        .parse()
        .unwrap();
    l.close().unwrap();
    let inputs = inputs_of(&ld);
    Parked {
        local: Rdy::open(&ld).unwrap(),
        dir,
        repo,
        base,
        tip,
        source,
        inputs,
    }
}

/// D-HE3DQ: the landing of a parked decision's view passes the check of a holder at the hub's
/// tip, which never held the landing that the pull took off canon, and moves its canon.
#[test]
fn r7870_a_parked_landing_passes_the_hubs_check() {
    use rdy_engine::sync_fetch::{self, HubState};
    use rdy_engine::sync_replay::{self, PullRequest};
    use rdy_store::take_batch::FetchTarget;
    let _clock = rdy_engine::pin_clock(AT);
    let Parked {
        dir,
        repo,
        base,
        tip,
        source,
        local: mut l,
        inputs,
    } = parked_setup();
    let (pd, ld) = (dir.path().join("p"), dir.path().join("l"));
    let at = |name: &str| dir.path().join(name);
    let canon = StreamPurpose::CanonHistory;
    export(&pd, canon, tip, Some(base), &at("fetch"));
    let target = FetchTarget {
        remote: "origin".into(),
        url: HUB_URL.into(),
        purpose: canon,
        root: tip,
        view: None,
    };
    sync_fetch::fetch(&mut l, &files(&[&at("fetch")]), &target).unwrap();
    let puller = Session {
        actor: "human:puller".into(),
        run: None,
        role: Role::Writer,
        kind: SessionKind::Human,
    };
    let out = sync_replay::pull(
        &mut l,
        &puller,
        &PullRequest {
            remote: "origin".into(),
            hub: HubState {
                repo_id: Some(repo),
                canon: Some(tip),
            },
            take: false,
            strict: true,
        },
    )
    .unwrap();
    assert_eq!(out.view.as_deref(), Some("pull-1"), "{out:?}");
    answer_items(&mut l, "pull-1");
    let proposed = l
        .propose(&puller, "pull-1", "pull", Some("test summary"))
        .unwrap();
    confirm_exceptions(&mut l);
    let landing: Hash = l
        .land(&session(Role::Approver), &proposed.id)
        .unwrap()
        .parse()
        .unwrap();
    l.close().unwrap();
    export(&ld, canon, landing, Some(tip), &at("push"));
    export(&pd, canon, tip, None, &at("hub"));

    let hub = StoreHandle::create_holder(&at("holder"), repo).unwrap();
    let s0 = hub.snapshot().unwrap();
    let seed = check(&s0, &[&at("hub")]).unwrap();
    assert_eq!(
        hub.move_canon(&seed, CanonMove::Seed, None).unwrap(),
        moved(tip)
    );
    let s1 = hub.snapshot().unwrap();
    assert!(s1.check_landing(source, &inputs).is_err(), "never held");
    let q = check(&s1, &[&at("push")]).unwrap();
    let pushed = pushed_check(&s1, &q, landing, &inputs).unwrap();
    assert!(pushed.pass, "{pushed:#?}");
    assert_eq!(
        hub.move_canon(&q, CanonMove::Extend, Some(tip)).unwrap(),
        moved(landing)
    );
    let held = hub.snapshot().unwrap();
    assert!(held.check_landing(landing, &inputs).unwrap().pass);
}

/// FAC-1358: a block under a section whose creation a removal erased parks. The person takes the
/// text-free mark out, creates the section again and lands; a holder at the hub's tip passes the
/// push and moves its canon.
#[test]
fn r7909_a_landing_that_recreates_a_removed_parent_passes_the_hubs_check() {
    recreated_parent_passes_the_hubs_check(false);
}

/// FAC-1528: the person creates the section again with the mark still in the view, so the
/// landing carries it.
#[test]
fn r8104_a_landing_that_carries_a_removal_mark_passes_the_hubs_check() {
    recreated_parent_passes_the_hubs_check(true);
}

/// The body of the two tests above; with `keep_marks` the mark stays in the view and lands.
fn recreated_parent_passes_the_hubs_check(keep_marks: bool) {
    use rdy_engine::sync_fetch::{self, HubState};
    use rdy_engine::sync_replay::{self, PullRequest};
    use rdy_store::take_batch::FetchTarget;
    let _clock = rdy_engine::pin_clock(AT);
    let Parked {
        dir,
        repo,
        base,
        tip,
        local: mut l,
        inputs,
        ..
    } = parked_setup();
    let (pd, ld) = (dir.path().join("p"), dir.path().join("l"));
    let at = |name: &str| dir.path().join(name);
    let canon = StreamPurpose::CanonHistory;
    let doc = l
        .read()
        .materialized(&Scope::Canon)
        .unwrap()
        .iter()
        .find(|b| b.parent.is_none() && b.field_str("name") == Some("spec"))
        .unwrap()
        .id
        .to_string();
    let section = |id: &str, title: &str| {
        json!([{"op": "create", "type": "section", "id": id, "parent": doc,
            "fields": {"title": title}}])
    };
    let n = write_j(&mut l, "s", section("$n", "Part")).created["$n"].clone();
    land_stable(&mut l, "s");
    let claim = json!([{"op": "create", "type": "claim", "parent": n, "body": "Kid."}]);
    write_j(&mut l, "k", claim);
    land_stable(&mut l, "k");
    l.redact_in(
        &session(Role::Writer),
        "redact",
        RedactInput {
            targets: vec![n.clone()],
            reason_class: "secret".into(),
            reason: "a leaked code".into(),
            dry_run: false,
        },
    )
    .unwrap();
    confirm_exceptions(&mut l);
    land_stable(&mut l, "redact");

    export(&pd, canon, tip, Some(base), &at("fetch"));
    let target = FetchTarget {
        remote: "origin".into(),
        url: HUB_URL.into(),
        purpose: canon,
        root: tip,
        view: None,
    };
    sync_fetch::fetch(&mut l, &files(&[&at("fetch")]), &target).unwrap();
    let out = sync_replay::pull(
        &mut l,
        &puller(),
        &PullRequest {
            remote: "origin".into(),
            hub: HubState {
                repo_id: Some(repo),
                canon: Some(tip),
            },
            take: false,
            strict: true,
        },
    )
    .unwrap();
    assert_eq!(out.view.as_deref(), Some("pull-1"), "{out:?}");
    let marks: Vec<String> = l
        .read()
        .included("pull-1")
        .iter()
        .filter(|c| l.store().reader().change(c).unwrap().ops.is_empty())
        .map(Hash::to_string)
        .collect();
    if !keep_marks {
        l.view_exclude(&puller(), "pull-1", &marks, false).unwrap();
    }
    // new text: the removed content stays removed
    write_j(&mut l, "pull-1", section(&n, "Part, again"));
    answer_items(&mut l, "pull-1");
    let proposed = l
        .propose(&puller(), "pull-1", "pull", Some("test summary"))
        .unwrap();
    assert!(proposed.ready, "{:#?}", proposed.issues);
    confirm_exceptions(&mut l);
    let landing: Hash = l
        .land(&session(Role::Approver), &proposed.id)
        .unwrap()
        .parse()
        .unwrap();
    if keep_marks {
        let carried = l.store().reader().landing(&landing).unwrap().changes;
        let carries = marks.iter().any(|m| carried.contains(&m.parse().unwrap()));
        assert!(carries, "{marks:?} {carried:?}");
    }
    l.close().unwrap();
    export(&ld, canon, landing, Some(tip), &at("push"));
    export(&pd, canon, tip, None, &at("hub"));

    let hub = StoreHandle::create_holder(&at("holder"), repo).unwrap();
    let s0 = hub.snapshot().unwrap();
    let seed = check(&s0, &[&at("hub")]).unwrap();
    assert_eq!(
        hub.move_canon(&seed, CanonMove::Seed, None).unwrap(),
        moved(tip)
    );
    let s1 = hub.snapshot().unwrap();
    let q = check(&s1, &[&at("push")]).unwrap();
    let pushed = pushed_check(&s1, &q, landing, &inputs).unwrap();
    assert!(pushed.pass, "{pushed:#?}");
    assert_eq!(
        hub.move_canon(&q, CanonMove::Extend, Some(tip)).unwrap(),
        moved(landing)
    );
}

/// What the engine's own evaluator gives for landing `l` on the published state of `r`.
fn oracle(r: &Rdy, l: Hash, inputs: &CheckInputs) -> LandingCheck {
    let st = r.read();
    let record = st.reader().landing(&l).unwrap();
    rdy_engine::landing_check::check_landing(&st, &record, inputs).unwrap()
}

/// D-0WWYR: the check judges the landing on its own `prev` with the pack and settings the caller
/// passes, in a project and in a holder that holds the landing; bad inputs are refused.
#[test]
fn scc6_check_landing_uses_prev_pack_and_settings() {
    let _clock = rdy_engine::pin_clock(AT);
    let c = checked();
    // the advisory pack is the project's own; the blocking one gives one row on the claim
    let r = Rdy::open(c.dir.path()).unwrap();
    let want_adv = oracle(&r, c.l2, &c.advisory);
    let want_blk = oracle(&r, c.l2, &c.blocking);
    assert!(want_adv.pass, "{want_adv:#?}");
    assert!(!want_blk.pass);
    assert_eq!(
        want_blk
            .rows
            .iter()
            .map(|i| (i.code, i.block.as_ref().map(|b| b.to_string())))
            .collect::<Vec<_>>(),
        vec![(rdy_engine::E_RULE_CHECK, Some(c.claim.clone()))]
    );
    assert_eq!(oracle(&r, c.l1, &c.blocking).rows, vec![]);
    let repo = repo_of(&r);
    // a later landing over the claim: the check still judges l2 on l1
    drop(r);
    let mut r = Rdy::open(c.dir.path()).unwrap();
    write_j(
        &mut r,
        "later",
        json!([{"op": "update", "id": c.claim, "fields": {"ok": true}}]),
    );
    let l3 = land_stable(&mut r, "later");
    assert_eq!(oracle(&r, l3, &c.blocking).rows, vec![]);
    r.close().unwrap();

    let p = StoreHandle::open(c.dir.path()).unwrap();
    let snap = p.snapshot().unwrap();
    assert_eq!(snap.check_landing(c.l2, &c.advisory).unwrap(), want_adv);
    assert_eq!(snap.check_landing(c.l2, &c.blocking).unwrap(), want_blk);
    assert!(snap.check_landing(l3, &c.blocking).unwrap().pass);
    // inputs out of their ranges are refused before any check
    let mut bad = c.blocking.clone();
    bad.coverage_target = 101;
    let e = snap.check_landing(c.l2, &bad).unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            "E_BAD_INPUT",
            "coverage target 101 is outside 0 to 100",
            "pass a coverage target from 0 to 100"
        )
    );
    let mut bad = c.blocking.clone();
    bad.propose_changes = 0;
    let e = snap.check_landing(c.l2, &bad).unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            "E_BAD_INPUT",
            "propose changes 0 is outside 1 to 1000",
            "pass a propose changes count from 1 to 1000"
        )
    );
    let mut bad = c.blocking.clone();
    bad.decisions_home = Some(" ".into());
    let e = snap.check_landing(c.l2, &bad).unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            "E_BAD_INPUT",
            "decisions home is empty",
            "pass none for no decisions home"
        )
    );
    // a landing the snapshot does not hold
    let e = snap
        .check_landing(Hash::of(b"no such landing"), &c.advisory)
        .unwrap_err();
    assert_eq!(e.code, "E_NOT_FOUND", "{e:#?}");
    // the push of l1..l3 to a holder: the holder's check equals the project's
    let file = c.dir.path().join("canon.rdysync");
    let out = File::create(&file).unwrap();
    snap.write_history(StreamPurpose::CanonHistory, l3, None, &BTreeSet::new(), out)
        .unwrap();
    drop(snap);
    p.close().unwrap();
    let hub = tempfile::tempdir().unwrap();
    let h = StoreHandle::create_holder(hub.path(), repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let q = check(&s0, &[&file]).unwrap();
    assert_eq!(h.move_canon(&q, CanonMove::Seed, None).unwrap(), moved(l3));
    let hs = h.snapshot().unwrap();
    assert_eq!(hs.check_landing(c.l2, &c.advisory).unwrap(), want_adv);
    assert_eq!(hs.check_landing(c.l2, &c.blocking).unwrap(), want_blk);
    // a first landing checks in the holder too
    assert!(hs.check_landing(c.l1, &c.blocking).unwrap().pass);
    // a holder captures no gate inputs: they are the pushing project's
    assert_eq!(hs.capture_gate_inputs().unwrap_err().code, "E_BAD_INPUT");
    h.close().unwrap();
}

/// The check module of the `body-required` fixture: it compiles, and passes a block with a body.
const CHECK_MODULE: &[u8] = include_bytes!("../../../rdy-qa/fixtures/wasm/body-required.wasm");

/// [`CHECK_MODULE`] with a custom section appended, `len` bytes in all: a module that compiles.
fn padded_module(len: usize) -> Vec<u8> {
    // id 0, the section size as 5-byte LEB128, then the name "x" and its payload
    let size = len - CHECK_MODULE.len() - 6;
    let mut m = CHECK_MODULE.to_vec();
    m.push(0);
    let mut n = u32::try_from(size).unwrap();
    for i in 0..5 {
        let byte = (n & 0x7f) as u8;
        n >>= 7;
        m.push(if i < 4 { byte | 0x80 } else { byte });
    }
    m.extend_from_slice(&[1, b'x']);
    m.resize(len, 0);
    m
}

/// A select that matches no block of these projects.
pub(crate) const SELECTS_NOTHING: &str = "type = doc and fields.name = no-such-doc";

/// `base` with one typed module rule `name` added, selecting `select`, with `test`.
fn with_module(base: &CheckInputs, name: &str, select: &str, test: ModuleTest) -> CheckInputs {
    let mut inputs = base.clone();
    inputs.pack.rules.push(RuleInput {
        name: name.to_string(),
        select: select.to_string(),
        test: RuleTestSpec::Module(test),
        severity: RuleSeverity::Blocking,
        message: "m".to_string(),
        fix: "f".to_string(),
    });
    inputs
}

/// The typed module rules over a limit a pack file's rule meets, each on `base` and selecting
/// `select`, with the refusal message a caller gets: a module of 1 MiB and one byte, depth 4,
/// args of 8193 bytes, and an args integer past 2^53.
pub(crate) fn over_limit_module_inputs(
    base: &CheckInputs,
    select: &str,
) -> Vec<(CheckInputs, &'static str)> {
    let ok = ModuleTest {
        module: CHECK_MODULE.to_vec(),
        args: None,
        depth: None,
    };
    vec![
        (
            with_module(
                base,
                "big",
                select,
                ModuleTest {
                    module: padded_module(rdy_schema::MAX_MODULE_BYTES + 1),
                    ..ok.clone()
                },
            ),
            "invalid pack: rule big module is 1048577 bytes; a module takes at most 1048576",
        ),
        (
            with_module(
                base,
                "deep",
                select,
                ModuleTest {
                    depth: Some(4),
                    ..ok.clone()
                },
            ),
            "invalid pack: rule deep depth must be 0 to 3",
        ),
        (
            with_module(
                base,
                "wide",
                select,
                ModuleTest {
                    args: Some(BTreeMap::from([(
                        "k".to_string(),
                        ArgValue::Str("x".repeat(rdy_schema::MAX_ARGS_BYTES)),
                    )])),
                    ..ok.clone()
                },
            ),
            "invalid pack: rule wide args: at most 8192 bytes",
        ),
        (
            with_module(
                base,
                "huge",
                select,
                ModuleTest {
                    args: Some(BTreeMap::from([(
                        "k".to_string(),
                        ArgValue::Int(rdy_schema::MAX_ARGS_INT + 1),
                    )])),
                    ..ok.clone()
                },
            ),
            "invalid pack: rule huge args: only strings, integers, booleans, null, lists and mappings",
        ),
    ]
}

/// The valid form of [`over_limit_module_inputs`]'s rules: a module, depth 3 and args each at
/// the limit, selecting `select`.
pub(crate) fn at_limit_module_inputs(base: &CheckInputs, select: &str) -> CheckInputs {
    with_module(
        base,
        "at-limit",
        select,
        ModuleTest {
            module: padded_module(rdy_schema::MAX_MODULE_BYTES),
            args: Some(BTreeMap::from([(
                "k".to_string(),
                ArgValue::Str("x".repeat(rdy_schema::MAX_ARGS_BYTES - 8)),
            )])),
            depth: Some(3),
        },
    )
}

/// D-WV7ZS: a typed module rule a caller builds keeps the limits of a pack file's rule. The
/// landing check refuses it before any rule is copied or compiled, whatever its select matches,
/// with the pack file's words; core's evaluator refuses it as the pack's `E_CONFIG`.
#[test]
fn scc6_check_landing_refuses_over_limit_module_rules() {
    let _clock = rdy_engine::pin_clock(AT);
    let c = checked();
    let p = StoreHandle::open(c.dir.path()).unwrap();
    let snap = p.snapshot().unwrap();
    // the limits themselves pass, on a rule that selects nothing and one that selects the doc
    for select in [SELECTS_NOTHING, "type = doc"] {
        let ok = at_limit_module_inputs(&c.advisory, select);
        snap.check_landing(c.l2, &ok).unwrap();
    }
    for select in [SELECTS_NOTHING, "type = claim"] {
        for (inputs, want) in over_limit_module_inputs(&c.advisory, select) {
            let e = snap.check_landing(c.l2, &inputs).unwrap_err();
            assert_eq!(
                (e.code, e.message.as_str(), e.fix.as_str()),
                (
                    "E_BAD_INPUT",
                    want,
                    "pass a pack whose module rules are within the limits"
                ),
                "{select}"
            );
        }
    }
    drop(snap);
    p.close().unwrap();
    // core's evaluator, which takes no adapter check, refuses the same rules at compile
    let r = Rdy::open(c.dir.path()).unwrap();
    let st = r.read();
    let record = st.reader().landing(&c.l2).unwrap();
    for select in [SELECTS_NOTHING, "type = claim"] {
        for (inputs, want) in over_limit_module_inputs(&c.advisory, select) {
            let e = rdy_engine::landing_check::check_landing(&st, &record, &inputs).unwrap_err();
            assert_eq!((e.code, e.message.as_str()), ("E_CONFIG", want), "{select}");
        }
    }
}

/// Writes the canon history of the project at `dir` at `root`, less `base`'s closure, to `out`.
fn export_canon(dir: &Path, root: Hash, base: Option<Hash>, out: &Path) {
    export(dir, StreamPurpose::CanonHistory, root, base, out);
}

/// Whether the snapshot of `h` holds none of `keys`.
fn holds_none(h: &StoreHandle, keys: &[ObjectKey]) -> bool {
    h.snapshot()
        .unwrap()
        .has_objects(keys)
        .unwrap()
        .iter()
        .all(|p| !p.present)
}

/// D-0WWYR (fix round 1): a hub checks the landings of a push while they are only in its checked
/// quarantine, before any move: the first push to an empty holder, and a push that extends a
/// seeded one. The check equals the project's own, a failing check stores nothing and moves no
/// canon, and the guarded move still compares the expected tip afterwards.
#[test]
fn scc6_check_landing_of_a_quarantined_push_before_intake() {
    let _clock = rdy_engine::pin_clock(AT);
    let c = checked();
    let r = Rdy::open(c.dir.path()).unwrap();
    let want_adv = oracle(&r, c.l2, &c.advisory);
    let want_blk = oracle(&r, c.l2, &c.blocking);
    let want_l1 = oracle(&r, c.l1, &c.blocking);
    let repo = repo_of(&r);
    r.close().unwrap();
    assert!(want_adv.pass && !want_blk.pass && want_l1.pass);
    let first = c.dir.path().join("first.rdysync");
    export_canon(c.dir.path(), c.l2, None, &first);
    let at_l1 = c.dir.path().join("l1.rdysync");
    export_canon(c.dir.path(), c.l1, None, &at_l1);
    let next = c.dir.path().join("next.rdysync");
    export_canon(c.dir.path(), c.l2, Some(c.l1), &next);

    // the first push to an empty holder
    let hub = tempfile::tempdir().unwrap();
    let h = StoreHandle::create_holder(hub.path(), repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let q = check(&s0, &[&first]).unwrap();
    // the stored-only check does not see the quarantine
    assert_eq!(
        s0.check_landing(c.l2, &c.advisory).unwrap_err().code,
        "E_NOT_FOUND"
    );
    assert_eq!(pushed_check(&s0, &q, c.l2, &c.blocking).unwrap(), want_blk);
    assert_eq!(pushed_check(&s0, &q, c.l1, &c.blocking).unwrap(), want_l1);
    assert_eq!(pushed_check(&s0, &q, c.l2, &c.advisory).unwrap(), want_adv);
    // a landing neither the push nor the holder holds
    assert_eq!(
        pushed_check(&s0, &q, Hash::of(b"no such landing"), &c.advisory)
            .unwrap_err()
            .code,
        "E_NOT_FOUND"
    );
    // inputs out of range are refused first
    let mut bad = c.advisory.clone();
    bad.coverage_target = 101;
    assert_eq!(
        pushed_check(&s0, &q, c.l2, &bad).unwrap_err().code,
        "E_BAD_INPUT"
    );
    // the failing check stored nothing and moved no canon
    assert_eq!(h.snapshot().unwrap().canon(), None);
    assert!(holds_none(&h, &q.facts().objects));
    // the passing check, then the guarded move: a wrong expectation is still Behind
    assert_eq!(
        h.move_canon(&q, CanonMove::Seed, Some(c.l1)).unwrap(),
        Moved::Behind { tip: None }
    );
    assert_eq!(
        h.move_canon(&q, CanonMove::Seed, None).unwrap(),
        moved(c.l2)
    );
    let s1 = h.snapshot().unwrap();
    assert_eq!(s1.check_landing(c.l2, &c.advisory).unwrap(), want_adv);
    h.close().unwrap();

    // a push that extends a seeded holder
    let hub = tempfile::tempdir().unwrap();
    let h = StoreHandle::create_holder(hub.path(), repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let q1 = check(&s0, &[&at_l1]).unwrap();
    assert_eq!(
        h.move_canon(&q1, CanonMove::Seed, None).unwrap(),
        moved(c.l1)
    );
    let s1 = h.snapshot().unwrap();
    let q2 = check(&s1, &[&next]).unwrap();
    // a quarantine checked on another snapshot is refused
    assert_eq!(
        pushed_check(&s1, &q1, c.l1, &c.advisory).unwrap_err().code,
        "E_BAD_INPUT"
    );
    assert_eq!(
        s1.check_landing(c.l2, &c.blocking).unwrap_err().code,
        "E_NOT_FOUND"
    );
    assert_eq!(pushed_check(&s1, &q2, c.l2, &c.blocking).unwrap(), want_blk);
    assert_eq!(pushed_check(&s1, &q2, c.l2, &c.advisory).unwrap(), want_adv);
    // a landing the holder stores checks as the stored check does
    assert_eq!(
        pushed_check(&s1, &q2, c.l1, &c.blocking).unwrap(),
        s1.check_landing(c.l1, &c.blocking).unwrap()
    );
    assert_eq!(h.snapshot().unwrap().canon(), Some(c.l1));
    assert!(holds_none(
        &h,
        &[ObjectKey {
            kind: rdy_store::kinds::LANDING,
            hash: c.l2
        }]
    ));
    assert_eq!(
        h.move_canon(&q2, CanonMove::Extend, Some(c.l1)).unwrap(),
        moved(c.l2)
    );
    h.close().unwrap();
}

/// D-0WWYR (fix round 2): the `prev` of a pushed landing may be one the holder stores only
/// through a tag. A holder that took tag `v1.0.0` at `l1`, and has no canon, checks the
/// incremental canon push of `l2` (less `l1`'s closure) before its first canon move: the check
/// equals the project's own, stores nothing and moves no canon. The check reads the records the
/// quarantine checked, not the batch file again: a file emptied after the check changes nothing.
#[test]
fn scc6_check_landing_of_a_push_onto_a_tagged_base() {
    let _clock = rdy_engine::pin_clock(AT);
    let c = checked();
    let mut r = Rdy::open(c.dir.path()).unwrap();
    r.tag(
        &session(Role::Approver),
        "v1.0.0",
        Some(&c.l1.to_string()),
        None,
    )
    .unwrap();
    let v1 = r
        .store()
        .tags()
        .unwrap()
        .into_iter()
        .find(|(n, _, _)| n == "v1.0.0")
        .unwrap()
        .1;
    let mut out = Vec::new();
    rdy_engine::stream_export::write(&r.read(), v1, &BTreeSet::new(), &mut out).unwrap();
    let t1 = c.dir.path().join("t1.rdysync");
    std::fs::write(&t1, out).unwrap();
    let want_adv = oracle(&r, c.l2, &c.advisory);
    let want_blk = oracle(&r, c.l2, &c.blocking);
    let want_l1 = oracle(&r, c.l1, &c.blocking);
    let repo = repo_of(&r);
    r.close().unwrap();
    assert!(want_adv.pass && !want_blk.pass && want_l1.pass);
    let next = c.dir.path().join("next.rdysync");
    export_canon(c.dir.path(), c.l2, Some(c.l1), &next);

    let hub = tempfile::tempdir().unwrap();
    let h = StoreHandle::create_holder(hub.path(), repo).unwrap();
    h.take(
        &[File::open(&t1).unwrap()],
        rdy_adapter::take::UploadTarget {
            tag: "v1.0.0".into(),
            landing: c.l1,
        },
    )
    .unwrap();
    let s0 = h.snapshot().unwrap();
    assert_eq!(s0.canon(), None);
    let q = check(&s0, &[&next]).unwrap();
    assert_eq!(
        s0.canon_chain(&q).unwrap(),
        ChainFacts {
            head: None,
            entered: vec![c.l1, c.l2],
            holds_expected: false,
            replaced: vec![],
        }
    );
    // the hub's file is emptied after the check: the quarantine keeps its records
    std::fs::write(&next, b"").unwrap();
    assert_eq!(pushed_check(&s0, &q, c.l2, &c.blocking).unwrap(), want_blk);
    assert_eq!(pushed_check(&s0, &q, c.l2, &c.advisory).unwrap(), want_adv);
    // the tagged base checks as the stored check does
    assert_eq!(pushed_check(&s0, &q, c.l1, &c.blocking).unwrap(), want_l1);
    // the checks stored nothing and moved no canon
    assert_eq!(h.snapshot().unwrap().canon(), None);
    assert!(holds_none(
        &h,
        &[ObjectKey {
            kind: rdy_store::kinds::LANDING,
            hash: c.l2
        }]
    ));
    // the guarded first move, over the tagged base
    assert_eq!(
        h.move_canon(&q, CanonMove::Seed, Some(c.l1)).unwrap(),
        Moved::Behind { tip: None }
    );
    assert_eq!(
        h.move_canon(&q, CanonMove::Seed, None).unwrap(),
        moved(c.l2)
    );
    let s1 = h.snapshot().unwrap();
    assert_eq!(s1.check_landing(c.l2, &c.blocking).unwrap(), want_blk);
    h.close().unwrap();
}

/// D-0WWYR: work in flight in a view changes nothing, and `assessment_matches` says whether the
/// landing's stored assessment names the pack and config digests of the inputs.
#[test]
fn scc6_check_landing_ignores_views_and_reports_digest_match() {
    let _clock = rdy_engine::pin_clock(AT);
    let c = checked();
    let p = StoreHandle::open(c.dir.path()).unwrap();
    let before = p.snapshot().unwrap();
    let adv = before.check_landing(c.l2, &c.advisory).unwrap();
    let blk = before.check_landing(c.l2, &c.blocking).unwrap();
    assert!(adv.assessment_matches, "{adv:#?}");
    assert!(!blk.assessment_matches, "{blk:#?}");
    // another setting changes only the config digest
    let mut strict = c.advisory.clone();
    strict.require_up_to_date = !strict.require_up_to_date;
    let other = before.check_landing(c.l2, &strict).unwrap();
    assert_eq!(other.rows, adv.rows);
    assert!(!other.assessment_matches);
    drop(before);
    p.close().unwrap();
    // a view puts the claim right, in flight: the check reads no view
    let mut r = Rdy::open(c.dir.path()).unwrap();
    write_j(
        &mut r,
        "fix",
        json!([{"op": "update", "id": c.claim, "fields": {"ok": true}}]),
    );
    r.close().unwrap();
    let p = StoreHandle::open(c.dir.path()).unwrap();
    let after = p.snapshot().unwrap();
    assert!(after.view_head("fix").unwrap().is_some());
    assert_eq!(after.check_landing(c.l2, &c.advisory).unwrap(), adv);
    assert_eq!(after.check_landing(c.l2, &c.blocking).unwrap(), blk);
    p.close().unwrap();
}

// ---------------------------------------------------------------------------------------------
// render and gate inputs

/// The facts of gate inputs, to compare them.
fn gate_facts(i: &CheckInputs) -> String {
    format!(
        "{} {} {:?} {:?} {:?} {} {}",
        i.pack.name,
        i.pack.version,
        i.coverage_gate,
        i.coverage_target,
        i.decisions_home,
        i.propose_changes,
        i.require_up_to_date
    )
}

/// D-QMZ92, D-H0BZN, D-8RGWW: the render inputs of a requested tag are captured explicitly, with
/// the tag's own disagreement list: a tag at canon's head carries canon's open disagreements, a
/// tag at a past landing carries none.
#[test]
fn scc6_render_inputs_include_tag_disagreements() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let mut r = project(dir.path());
    let spec = write_in(
        &mut r,
        "spec",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "The rule holds."}
        ]),
    );
    land(&mut r, "spec");
    tag(&mut r, "v1.0.0");
    let target = spec.created["$c"].clone();
    write_in(
        &mut r,
        "notes",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Reading"}},
            {"op": "create", "type": "claim", "parent": "$s", "body": format!("Readers rely on {{{{{target}}}}}.")}
        ]),
    );
    land(&mut r, "notes");
    write_in(
        &mut r,
        "retire",
        json!([{"op": "update", "id": spec.created["$s"], "fields": {"lifecycle": "deprecated"}}]),
    );
    let head = land(&mut r, "retire");
    tag(&mut r, "v2.0.0");
    // the oracles: the renderer's capture at each tag's landing
    let want_v2: RenderInputs =
        rdy_render::render_input::capture_inputs(&r.read(), &Scope::At(head)).unwrap();
    assert!(!want_v2.disagreements.is_empty(), "{want_v2:#?}");
    let l1 = r
        .store()
        .tags()
        .unwrap()
        .into_iter()
        .find(|(n, _, _)| n == "v1.0.0")
        .map(|(_, h, _)| r.store().read_tag(&h).unwrap().landing)
        .unwrap();
    let want_v1 = rdy_render::render_input::capture_inputs(&r.read(), &Scope::At(l1)).unwrap();
    assert!(want_v1.disagreements.is_empty());
    let want_gate = gate_facts(&CheckInputs::of_state(&r.read()));
    r.close().unwrap();

    let h = StoreHandle::open(dir.path()).unwrap();
    let snap = h.snapshot().unwrap();
    assert_eq!(snap.capture_render_inputs("v2.0.0").unwrap(), want_v2);
    // `2.0.0` finds `v2.0.0`
    assert_eq!(snap.capture_render_inputs("2.0.0").unwrap(), want_v2);
    assert_eq!(snap.capture_render_inputs("v1.0.0").unwrap(), want_v1);
    assert_eq!(
        snap.capture_render_inputs("v3.0.0").unwrap_err().code,
        "E_NOT_FOUND"
    );
    // the gate inputs of the push are the project's, as the engine reads them
    let gate = snap.capture_gate_inputs().unwrap();
    assert_eq!(gate_facts(&gate), want_gate);
    h.close().unwrap();
}

/// A removal applied after a snapshot invalidates every check bound to it: the move refuses with
/// E_REDACTED_STATE and writes nothing, and the snapshot's reads refuse too.
#[test]
fn scc6_removal_invalidates_captured_check() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let mut r = project(&dir.path().join("p"));
    let repo = repo_of(&r);
    let w = doc(&mut r, "work", "Intro", "Public words.");
    let secret = write_in(
        &mut r,
        "work",
        json!([{"op": "create", "type": "prose", "id": "$x", "parent": w.created["$s"], "body": "The launch code is ZEBRA-7731."}]),
    );
    let l1 = land(&mut r, "work");
    let v1 = tag(&mut r, "v1.0.0");
    let mut out = Vec::new();
    rdy_engine::stream_export::write(&r.read(), v1, &BTreeSet::new(), &mut out).unwrap();
    let t1 = dir.path().join("t1.rdysync");
    std::fs::write(&t1, out).unwrap();
    // the canon push, made before the removal
    let mut out = Vec::new();
    rdy_engine::stream_export::write_history(
        &r.read(),
        StreamPurpose::CanonHistory,
        l1,
        None,
        &BTreeSet::new(),
        &mut out,
    )
    .unwrap();
    let e1 = dir.path().join("e1.rdysync");
    std::fs::write(&e1, out).unwrap();

    let h = StoreHandle::create_holder(&dir.path().join("hub"), repo).unwrap();
    let up = |p: &Path, tag: &str, landing: Hash| {
        h.take(
            &[File::open(p).unwrap()],
            rdy_adapter::take::UploadTarget {
                tag: tag.into(),
                landing,
            },
        )
        .unwrap();
    };
    up(&t1, "v1.0.0", l1);
    let snap = h.snapshot().unwrap();
    let checked = check(&snap, &[&e1]).unwrap();
    assert!(snap.canon_chain(&checked).is_ok());
    // the push's landing checks before any move
    assert!(
        pushed_check(
            &snap,
            &checked,
            l1,
            &rdy_engine::landing_check::CheckInputs::of_state(&r.read())
        )
        .is_ok()
    );
    assert!(
        snap.check_landing(
            l1,
            &rdy_engine::landing_check::CheckInputs::of_state(&r.read())
        )
        .is_ok()
    );

    // the project removes the secret; the holder takes the removal with the next tag
    let target = secret.created["$x"].clone();
    remove(&mut r, &target);
    let v2 = tag(&mut r, "v2.0.0");
    let l2 = r.store().read_tag(&v2).unwrap().landing;
    let mut out = Vec::new();
    rdy_engine::stream_export::write(&r.read(), v2, &BTreeSet::new(), &mut out).unwrap();
    let t2 = dir.path().join("t2.rdysync");
    std::fs::write(&t2, out).unwrap();
    let inputs = rdy_engine::landing_check::CheckInputs::of_state(&r.read());
    r.close().unwrap();
    up(&t2, "v2.0.0", l2);

    // the captured check is stale: no move, and nothing written
    let e = h.move_canon(&checked, CanonMove::Seed, None).unwrap_err();
    assert_eq!(e.code, "E_REDACTED_STATE", "{e:#?}");
    let fresh = h.snapshot().unwrap();
    assert_eq!(fresh.canon(), None);
    assert_eq!(fresh.min_rdy(), snap.min_rdy());
    // the snapshot's own reads refuse as well
    assert_eq!(
        snap.canon_chain(&checked).unwrap_err().code,
        "E_REDACTED_STATE"
    );
    assert_eq!(
        snap.check_landing(l1, &inputs).unwrap_err().code,
        "E_REDACTED_STATE"
    );
    assert_eq!(
        pushed_check(&snap, &checked, l1, &inputs).unwrap_err().code,
        "E_REDACTED_STATE"
    );
    assert_eq!(snap.view_heads().unwrap_err().code, "E_REDACTED_STATE");
    h.close().unwrap();
}

// ---------------------------------------------------------------------------------------------
// the contract

/// FW-UP1a, D-KE83X, D-47HVF: the adapter's capabilities name the sync facts this build reads
/// and the moves it makes, from core's registries, and agree with the public contract's stream
/// facts.
#[test]
fn scc6_contract_reports_sync_capabilities() {
    let sync = &rdy_adapter::capabilities::sync_capabilities();
    assert_eq!(
        sync.stream_formats,
        rdy_store::sync_stream::READ_FORMATS.to_vec()
    );
    assert_eq!(sync.history_format, rdy_store::sync_stream::HISTORY_FORMAT);
    assert_eq!(
        sync.history_purposes,
        vec![StreamPurpose::CanonHistory, StreamPurpose::ViewHistory]
    );
    assert_eq!(
        sync.moves,
        vec!["seed", "extend", "force", "hold", "set_view_head"]
    );
    assert_eq!(sync.hub_canon.name, rdy_store::format::FEATURE_HUB_CANON);
    assert_eq!(
        sync.hub_canon.required_rdy,
        rdy_store::format::HUB_CANON_REQUIRED_RDY
    );
    assert_eq!(sync.hub_canon.required_rdy, "0.53.0");
    // the current public contract states the same stream facts
    let contract: Value = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../rdy-qa/fixtures/contracts/sync-client-v1.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let history = &contract["sync"]["history"];
    assert_eq!(history["format"], json!(sync.history_format));
    // format 5 (the canon state, D-GGTYA) came after that contract: it reads the same formats
    // before it
    assert_eq!(sync.stream_formats.last(), Some(&5));
    assert_eq!(
        history["read_formats"],
        json!(sync.stream_formats[..sync.stream_formats.len() - 1])
    );
    // and the capability serializes as a host reads it
    let v = serde_json::to_value(sync).unwrap();
    assert_eq!(
        v["history_purposes"],
        json!(["canon_history", "view_history"])
    );
    assert_eq!(v["hub_canon"]["required_rdy"], json!("0.53.0"));
    assert_eq!(v["hub_canon"]["class"], json!("incompatible"));
    // the format capabilities keep their own members
    let formats = serde_json::to_value(rdy_adapter::capabilities::format_capabilities()).unwrap();
    assert!(formats.get("sync").is_none());
}

// ---------------------------------------------------------------------------------------------
// final review fix round 1: removals and tags through a move

/// Whether the store of `r` reads object `k` as removed.
fn removed_in(r: &Rdy, k: &ObjectKey) -> bool {
    matches!(
        r.store().reader().get_kind_raw(k.kind, &k.hash),
        Err(rdy_store::StoreError::Redacted { .. })
    )
}

/// Final review finding 2 (D-FNRXT, D-47HVF): a canon history that carries a project's removal
/// is a valid push. The quarantine takes it; the move checks the removal's proof under the
/// writer and writes the incoming objects, the removal and the canon ref in one batch. A move
/// that is behind writes none of it. The removal ends every snapshot captured before it.
#[test]
fn scc6_removal_history_push_moves_with_its_removal() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let mut r = project(&pd);
    let repo = repo_of(&r);
    let w = doc(&mut r, "work", "Intro", "Public words.");
    let secret = write_in(
        &mut r,
        "work",
        json!([{"op": "create", "type": "prose", "id": "$x", "parent": w.created["$s"], "body": "The launch code is ZEBRA-7731."}]),
    );
    let l1 = land(&mut r, "work");
    r.close().unwrap();
    let e1 = dir.path().join("e1.rdysync");
    export(&pd, StreamPurpose::CanonHistory, l1, None, &e1);
    let h = StoreHandle::create_holder(&dir.path().join("hub"), repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let c1 = check(&s0, &[&e1]).unwrap();
    assert_eq!(h.move_canon(&c1, CanonMove::Seed, None).unwrap(), moved(l1));

    // the project removes the secret in a landing of its own, and pushes that increment
    let mut r = Rdy::open(&pd).unwrap();
    remove(&mut r, &secret.created["$x"]);
    let l2 = r.store().reader().canon_head().unwrap().unwrap();
    r.close().unwrap();
    let e2 = dir.path().join("e2.rdysync");
    export(&pd, StreamPurpose::CanonHistory, l2, Some(l1), &e2);

    let s1 = h.snapshot().unwrap();
    let c2 = check(&s1, &[&e2]).unwrap();
    assert_eq!(c2.facts().head, l2);
    assert_eq!(
        s1.canon_chain(&c2).unwrap(),
        ChainFacts {
            head: Some(l1),
            entered: vec![l2],
            holds_expected: true,
            replaced: vec![],
        }
    );
    let r = Rdy::open(&pd).unwrap();
    let keys: BTreeSet<ObjectKey> = c1
        .facts()
        .objects
        .iter()
        .chain(&c2.facts().objects)
        .copied()
        .collect();
    let gone: Vec<ObjectKey> = keys.into_iter().filter(|k| removed_in(&r, k)).collect();
    assert!(!gone.is_empty(), "the project removed objects");
    let inputs = rdy_engine::landing_check::CheckInputs::of_state(&r.read());
    drop(r);
    // the pushed landing checks before any move
    assert!(pushed_check(&s1, &c2, l2, &inputs).is_ok());

    // behind: nothing is written, the removal included
    assert_eq!(
        h.move_canon(&c2, CanonMove::Extend, Some(l2)).unwrap(),
        Moved::Behind { tip: Some(l1) }
    );
    assert_eq!(h.snapshot().unwrap().canon(), Some(l1));
    assert!(s1.view_heads().is_ok(), "no removal ran");

    // the move: the objects, the removal and the canon ref in one batch
    assert_eq!(
        h.move_canon(&c2, CanonMove::Extend, Some(l1)).unwrap(),
        moved(l2)
    );
    assert_eq!(h.snapshot().unwrap().canon(), Some(l2));
    assert_eq!(s1.view_heads().unwrap_err().code, "E_REDACTED_STATE");
    h.fsck().unwrap();
    drop((s0, c1, s1, c2));
    h.close().unwrap();
    let raw = Rdy::open_holder(&dir.path().join("hub")).unwrap();
    for k in &gone {
        assert!(removed_in(&raw, k), "the holder removed {k}");
    }
}

/// The source of a tag world: project P lands `p1`, Q is a copy of P at `p1`. P lands `p2` and
/// tags it `v2.0.0`; Q lands `q2` and tags it `v2.0.0` too. Returns P's histories at p1 and at
/// p2 less p1, Q's at q2 less p1, and the landings.
struct TagWorld {
    dir: tempfile::TempDir,
    repo: RepoId,
    p1: Hash,
    p2: Hash,
    q2: Hash,
    e1: PathBuf,
    e2: PathBuf,
    eq: PathBuf,
}

fn tag_world() -> TagWorld {
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let qd = dir.path().join("q");
    let mut p = project(&pd);
    let repo = repo_of(&p);
    doc(&mut p, "w0", "Canon", "The hub keeps one canon.");
    let p1 = land(&mut p, "w0");
    tag(&mut p, "v1.0.0");
    p.close().unwrap();
    copy_dir(&pd, &qd);
    let mut p = Rdy::open(&pd).unwrap();
    doc(&mut p, "w1", "Extend", "The canon moves forward.");
    let p2 = land(&mut p, "w1");
    tag(&mut p, "v2.0.0");
    p.close().unwrap();
    let mut q = Rdy::open(&qd).unwrap();
    doc(&mut q, "w2", "Other", "Another chain.");
    let q2 = land(&mut q, "w2");
    tag(&mut q, "v2.0.0");
    q.close().unwrap();
    let at = |n: &str| dir.path().join(format!("{n}.rdysync"));
    let canon = StreamPurpose::CanonHistory;
    export(&pd, canon, p1, None, &at("e1"));
    export(&pd, canon, p2, Some(p1), &at("e2"));
    export(&qd, canon, q2, Some(p1), &at("eq"));
    TagWorld {
        repo,
        p1,
        p2,
        q2,
        e1: at("e1"),
        e2: at("e2"),
        eq: at("eq"),
        dir,
    }
}

fn tag_names(snap: &Snapshot) -> Vec<(String, Hash)> {
    snap.tags()
        .unwrap()
        .into_iter()
        .map(|(_, t)| (t.name, t.landing))
        .collect()
}

/// Final review finding 3 (D-KE83X, D-BPYN8): a canon move takes the tags its history carries,
/// in the move's batch: the seed names `v1.0.0`, the extend `v2.0.0`. A push whose carried tag
/// names a version the hub names at another landing is `E_TAG_EXISTS`, and that move writes
/// nothing.
#[test]
fn scc6_canon_moves_take_carried_tags() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = tag_world();
    let h = StoreHandle::create_holder(&w.dir.path().join("hub"), w.repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let c1 = check(&s0, &[&w.e1]).unwrap();
    assert!(
        c1.facts()
            .objects
            .iter()
            .any(|k| k.kind == rdy_store::kinds::TAG)
    );
    assert_eq!(
        h.move_canon(&c1, CanonMove::Seed, None).unwrap(),
        moved(w.p1)
    );
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v1.0.0".to_string(), w.p1)]
    );
    let s1 = h.snapshot().unwrap();
    let c2 = check(&s1, &[&w.e2]).unwrap();
    assert_eq!(
        h.move_canon(&c2, CanonMove::Extend, Some(w.p1)).unwrap(),
        moved(w.p2)
    );
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v1.0.0".to_string(), w.p1), ("v2.0.0".to_string(), w.p2)]
    );
    // Q's force carries v2.0.0 at q2: refused before anything is written
    let s2 = h.snapshot().unwrap();
    let cq = check(&s2, &[&w.eq]).unwrap();
    let e = h.move_canon(&cq, CanonMove::Force, Some(w.p2)).unwrap_err();
    assert_eq!(e.code, "E_TAG_EXISTS", "{e:#?}");
    let after = h.snapshot().unwrap();
    assert_eq!(after.canon(), Some(w.p2));
    assert_eq!(
        tag_names(&after),
        [("v1.0.0".to_string(), w.p1), ("v2.0.0".to_string(), w.p2)]
    );
    drop((s0, c1, s1, c2, s2, cq, after));
    assert!(holds_none(
        &h,
        &[ObjectKey {
            kind: rdy_store::kinds::LANDING,
            hash: w.q2,
        }]
    ));
    h.fsck().unwrap();
    h.close().unwrap();
}

/// Finding 3 with a hold: a held chain names no version, and the extend from it with no new
/// batch takes the tags the held history carried.
#[test]
fn scc6_held_chain_tags_land_with_its_extend() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = tag_world();
    let h = StoreHandle::create_holder(&w.dir.path().join("hub"), w.repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let c1 = check(&s0, &[&w.e1]).unwrap();
    assert_eq!(
        h.move_canon(&c1, CanonMove::Seed, None).unwrap(),
        moved(w.p1)
    );
    let s1 = h.snapshot().unwrap();
    let c2 = check(&s1, &[&w.e2]).unwrap();
    assert_eq!(
        h.move_canon(&c2, CanonMove::Hold, Some(w.p1)).unwrap(),
        moved(w.p2)
    );
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v1.0.0".to_string(), w.p1)]
    );
    let s2 = h.snapshot().unwrap();
    let stored = s2.check_stored_head(w.p2).unwrap();
    assert_eq!(
        h.move_canon(&stored, CanonMove::Extend, Some(w.p1))
            .unwrap(),
        moved(w.p2)
    );
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v1.0.0".to_string(), w.p1), ("v2.0.0".to_string(), w.p2)]
    );
    drop((s0, c1, s1, c2, s2, stored));
    h.fsck().unwrap();
    h.close().unwrap();
}

/// A tagged clean replay, pushed: project P lands `p1` and then `p2` (tagged `v1.0.0` when
/// `hub_names_v1`); the hub seeds `p1` and extends to `p2` from P's histories. L, a copy of P at
/// `p1`, lands `l` and tags it `v1.0.0`, fetches the hub's canon from the holder and pulls with
/// a clean replay: canon `l2` follows `p2`, with `rebased_from = [l]`, and the tag stays on `l`
/// (D-KE83X). Returns the holder and L's canon history at `l2` less `p2`.
struct ReplayedTag {
    dir: tempfile::TempDir,
    hub: StoreHandle,
    p2: Hash,
    l: Hash,
    l2: Hash,
    push: PathBuf,
}

/// The URL of L's sync state with the hub.
const HUB_URL: &str = "https://127.0.0.1:9/r/demo";

fn replayed_tag(hub_names_v1: bool) -> ReplayedTag {
    use rdy_engine::sync_fetch::{self, HubState};
    use rdy_engine::sync_replay::{self, PULLED, PullRequest};
    use rdy_store::sync_state::{SyncCanon, SyncStep};
    use rdy_store::take_batch::FetchTarget;
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let ld = dir.path().join("l");
    let mut p = project(&pd);
    let repo = repo_of(&p);
    doc(&mut p, "w0", "Canon", "The hub keeps one canon.");
    let p1 = land(&mut p, "w0");
    p.close().unwrap();
    copy_dir(&pd, &ld);
    let mut p = Rdy::open(&pd).unwrap();
    doc(&mut p, "w1", "Extend", "The canon moves forward.");
    let p2 = land(&mut p, "w1");
    if hub_names_v1 {
        tag(&mut p, "v1.0.0");
    }
    p.close().unwrap();
    let at = |n: &str| dir.path().join(format!("{n}.rdysync"));
    let canon = StreamPurpose::CanonHistory;
    export(&pd, canon, p1, None, &at("e1"));
    export(&pd, canon, p2, Some(p1), &at("e2"));
    let hub = StoreHandle::create_holder(&dir.path().join("hub"), repo).unwrap();
    let s0 = hub.snapshot().unwrap();
    let c1 = check(&s0, &[&at("e1")]).unwrap();
    assert_eq!(
        hub.move_canon(&c1, CanonMove::Seed, None).unwrap(),
        moved(p1)
    );
    let s1 = hub.snapshot().unwrap();
    let c2 = check(&s1, &[&at("e2")]).unwrap();
    assert_eq!(
        hub.move_canon(&c2, CanonMove::Extend, Some(p1)).unwrap(),
        moved(p2)
    );
    drop((s0, c1, s1, c2));

    // L: a tagged local landing on p1
    let mut l = Rdy::open(&ld).unwrap();
    l.store_mut()
        .write_sync(
            "origin",
            vec![SyncStep::Canon(SyncCanon {
                repo_id: repo,
                url: HUB_URL.into(),
                fetched: Some(p1),
                applied: Some(p1),
                held: None,
            })],
        )
        .unwrap();
    doc(
        &mut l,
        "w2",
        "Local",
        "A local landing the hub has not seen.",
    );
    let lh = land(&mut l, "w2");
    tag(&mut l, "v1.0.0");

    // fetch the hub's canon from the holder, then pull with a clean replay
    let snap = hub.snapshot().unwrap();
    snap.write_history(
        canon,
        p2,
        Some(p1),
        &BTreeSet::<ObjectKey>::new(),
        File::create(at("fetch")).unwrap(),
    )
    .unwrap();
    drop(snap);
    let target = FetchTarget {
        remote: "origin".into(),
        url: HUB_URL.into(),
        purpose: canon,
        root: p2,
        view: None,
    };
    sync_fetch::fetch(&mut l, &files(&[&at("fetch")]), &target).unwrap();
    let puller = Session {
        actor: "human:puller".into(),
        run: None,
        role: Role::Writer,
        kind: SessionKind::Human,
    };
    let out = sync_replay::pull(
        &mut l,
        &puller,
        &PullRequest {
            remote: "origin".into(),
            hub: HubState {
                repo_id: Some(repo),
                canon: Some(p2),
            },
            take: false,
            strict: false,
        },
    )
    .unwrap();
    assert_eq!(out.status, PULLED, "{out:?}");
    let l2 = l.store().reader().canon_head().unwrap().unwrap();
    let rec = l.store().reader().landing(&l2).unwrap();
    assert_eq!(rec.prev, Some(p2));
    assert_eq!(rec.rebased_from, [lh]);
    let local: Vec<(String, Hash)> = l
        .store()
        .tags()
        .unwrap()
        .into_iter()
        .map(|(n, _, t)| (n, t.landing))
        .collect();
    assert!(local.contains(&("v1.0.0".to_string(), lh)), "{local:?}");
    l.close().unwrap();
    let push = at("push");
    export(&ld, canon, l2, Some(p2), &push);
    ReplayedTag {
        dir,
        hub,
        p2,
        l: lh,
        l2,
        push,
    }
}

/// Fix round 2 (final review finding 3, D-KE83X): a push after a tagged clean replay carries the
/// tag on its replay source `l`, which canon's new chain reaches through `rebased_from` only.
/// The extend names `v1.0.0` at `l` in its batch, and the holder stays whole.
#[test]
fn scc6_replayed_source_tag_lands_with_its_push() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = replayed_tag(false);
    let h = &w.hub;
    assert!(tag_names(&h.snapshot().unwrap()).is_empty());
    let s = h.snapshot().unwrap();
    let c = check(&s, &[&w.push]).unwrap();
    assert!(
        c.facts()
            .objects
            .iter()
            .any(|k| k.kind == rdy_store::kinds::TAG),
        "the push carries the tag"
    );
    assert_eq!(
        h.move_canon(&c, CanonMove::Extend, Some(w.p2)).unwrap(),
        moved(w.l2)
    );
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v1.0.0".to_string(), w.l)]
    );
    drop((s, c));
    h.fsck().unwrap();
    let ReplayedTag { hub, dir, .. } = w;
    hub.close().unwrap();
    drop(dir);
}

/// Fix round 2: the same push when the hub names `v1.0.0` at `p2` already is `E_TAG_EXISTS`,
/// and the move writes nothing: canon, the tags and the pushed landings stay as they were.
#[test]
fn scc6_replayed_source_tag_with_a_held_name_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = replayed_tag(true);
    let h = &w.hub;
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v1.0.0".to_string(), w.p2)]
    );
    let s = h.snapshot().unwrap();
    let c = check(&s, &[&w.push]).unwrap();
    let e = h.move_canon(&c, CanonMove::Extend, Some(w.p2)).unwrap_err();
    assert_eq!(e.code, "E_TAG_EXISTS", "{e:#?}");
    let after = h.snapshot().unwrap();
    assert_eq!(after.canon(), Some(w.p2));
    assert_eq!(tag_names(&after), [("v1.0.0".to_string(), w.p2)]);
    drop((s, c, after));
    assert!(holds_none(
        h,
        &[
            ObjectKey {
                kind: rdy_store::kinds::LANDING,
                hash: w.l,
            },
            ObjectKey {
                kind: rdy_store::kinds::LANDING,
                hash: w.l2,
            },
        ]
    ));
    h.fsck().unwrap();
    let ReplayedTag { hub, dir, .. } = w;
    hub.close().unwrap();
    drop(dir);
}

/// Fix round 2 (D-KE83X): a canon history carries the tags of every landing its closure holds,
/// attachment landings included. P lands `l1` with a secret, removes it in `l2` and tags `l2`
/// `v2.0.0`. P's history at `l1` brings the removal's proof and, with it, its human landing
/// `l2` and that landing's tag; the seed names `v2.0.0` at `l2`, as a fetch of the same history
/// into a project takes it.
#[test]
fn scc6_seed_takes_the_tag_of_an_attachment_landing() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let mut r = project(&pd);
    let repo = repo_of(&r);
    let w = doc(&mut r, "work", "Intro", "Public words.");
    let secret = write_in(
        &mut r,
        "work",
        json!([{"op": "create", "type": "prose", "id": "$x", "parent": w.created["$s"], "body": "The launch code is ZEBRA-7731."}]),
    );
    let l1 = land(&mut r, "work");
    remove(&mut r, &secret.created["$x"]);
    let l2 = r.store().reader().canon_head().unwrap().unwrap();
    assert_ne!(l1, l2);
    tag(&mut r, "v2.0.0");
    r.close().unwrap();
    let e1 = dir.path().join("e1.rdysync");
    export(&pd, StreamPurpose::CanonHistory, l1, None, &e1);
    let h = StoreHandle::create_holder(&dir.path().join("hub"), repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let c1 = check(&s0, &[&e1]).unwrap();
    let carried = |kind: u8, hash: Hash| c1.facts().objects.contains(&ObjectKey { kind, hash });
    assert!(
        carried(rdy_store::kinds::LANDING, l2),
        "the removal's proof brings its human landing"
    );
    assert_eq!(h.move_canon(&c1, CanonMove::Seed, None).unwrap(), moved(l1));
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v2.0.0".to_string(), l2)]
    );
    drop((s0, c1));
    h.fsck().unwrap();
    h.close().unwrap();
}

/// Fix round 2: the same attachment landing from a held chain. The hub seeds P's first landing
/// `p0`, then holds P's history at `l1` (it brings `l2` and its tag `v2.0.0`), which names no
/// version. The extend from the stored head `l1`, with no new batch, reads the holder's own
/// closure of `l1` and names `v2.0.0` at `l2`.
#[test]
fn scc6_held_attachment_landing_tag_lands_with_its_extend() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let mut r = project(&pd);
    let repo = repo_of(&r);
    let w = doc(&mut r, "work", "Intro", "Public words.");
    let p0 = land(&mut r, "work");
    let secret = write_in(
        &mut r,
        "work",
        json!([{"op": "create", "type": "prose", "id": "$x", "parent": w.created["$s"], "body": "The launch code is ZEBRA-7731."}]),
    );
    let l1 = land(&mut r, "work");
    remove(&mut r, &secret.created["$x"]);
    let l2 = r.store().reader().canon_head().unwrap().unwrap();
    tag(&mut r, "v2.0.0");
    r.close().unwrap();
    let e0 = dir.path().join("e0.rdysync");
    let e1 = dir.path().join("e1.rdysync");
    export(&pd, StreamPurpose::CanonHistory, p0, None, &e0);
    export(&pd, StreamPurpose::CanonHistory, l1, Some(p0), &e1);
    let h = StoreHandle::create_holder(&dir.path().join("hub"), repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let c0 = check(&s0, &[&e0]).unwrap();
    assert_eq!(h.move_canon(&c0, CanonMove::Seed, None).unwrap(), moved(p0));
    let s1 = h.snapshot().unwrap();
    let c1 = check(&s1, &[&e1]).unwrap();
    assert!(c1.facts().objects.contains(&ObjectKey {
        kind: rdy_store::kinds::LANDING,
        hash: l2,
    }));
    assert_eq!(
        h.move_canon(&c1, CanonMove::Hold, Some(p0)).unwrap(),
        moved(l1)
    );
    assert!(tag_names(&h.snapshot().unwrap()).is_empty());
    let s2 = h.snapshot().unwrap();
    let stored = s2.check_stored_head(l1).unwrap();
    assert_eq!(
        h.move_canon(&stored, CanonMove::Extend, Some(p0)).unwrap(),
        moved(l1)
    );
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v2.0.0".to_string(), l2)]
    );
    drop((s0, c0, s1, c1, s2, stored));
    h.fsck().unwrap();
    h.close().unwrap();
}

// ---------------------------------------------------------------------------------------------
// final review fix round 3: a retained removal's tag across the held boundary

/// A tagged removal that a take left off canon, then pushed: project P lands `l1` with a
/// secret, and the hub seeds `l1`. L, a copy of P at `l1`, removes the secret in landing `lr`
/// (with `removal`) or lands a plain landing `lr` (without), and tags `lr` `v1.0.0`. P lands
/// `p2` (tagged `v1.0.0` when `hub_names_v1`) and the hub extends to it. L fetches the hub's
/// canon and pulls with `take`: canon is `p2`, and `replaced/` keeps `lr`. L lands `n` on `p2`.
/// Returns the holder and L's canon history at `n` less `p2`. With `removal`, that history
/// brings the removal's proof, because its request names the secret's version, which the hub
/// holds below the push: the proof brings its human landing `lr` and that landing's tag.
struct RetainedRemoval {
    dir: tempfile::TempDir,
    hub: StoreHandle,
    p2: Hash,
    lr: Hash,
    n: Hash,
    push: PathBuf,
}

fn retained_removal(removal: bool, hub_names_v1: bool) -> RetainedRemoval {
    use rdy_engine::sync_fetch::{self, HubState};
    use rdy_engine::sync_replay::{self, PULLED, PullRequest};
    use rdy_store::sync_state::{SyncCanon, SyncStep};
    use rdy_store::take_batch::FetchTarget;
    let dir = tempfile::tempdir().unwrap();
    let pd = dir.path().join("p");
    let ld = dir.path().join("l");
    let mut p = project(&pd);
    let repo = repo_of(&p);
    let w = doc(&mut p, "work", "Intro", "Public words.");
    let secret = write_in(
        &mut p,
        "work",
        json!([{"op": "create", "type": "prose", "id": "$x", "parent": w.created["$s"], "body": "The launch code is ZEBRA-7731."}]),
    );
    let l1 = land(&mut p, "work");
    p.close().unwrap();
    copy_dir(&pd, &ld);
    let mut p = Rdy::open(&pd).unwrap();
    doc(&mut p, "w1", "Extend", "The canon moves forward.");
    let p2 = land(&mut p, "w1");
    if hub_names_v1 {
        tag(&mut p, "v1.0.0");
    }
    p.close().unwrap();
    let at = |n: &str| dir.path().join(format!("{n}.rdysync"));
    let canon = StreamPurpose::CanonHistory;
    export(&pd, canon, l1, None, &at("e1"));
    export(&pd, canon, p2, Some(l1), &at("e2"));
    let hub = StoreHandle::create_holder(&dir.path().join("hub"), repo).unwrap();
    let s0 = hub.snapshot().unwrap();
    let c1 = check(&s0, &[&at("e1")]).unwrap();
    assert_eq!(
        hub.move_canon(&c1, CanonMove::Seed, None).unwrap(),
        moved(l1)
    );
    let s1 = hub.snapshot().unwrap();
    let c2 = check(&s1, &[&at("e2")]).unwrap();
    assert_eq!(
        hub.move_canon(&c2, CanonMove::Extend, Some(l1)).unwrap(),
        moved(p2)
    );
    drop((s0, c1, s1, c2));

    // L: a tagged local landing on l1, a removal or a plain one
    let mut l = Rdy::open(&ld).unwrap();
    l.store_mut()
        .write_sync(
            "origin",
            vec![SyncStep::Canon(SyncCanon {
                repo_id: repo,
                url: HUB_URL.into(),
                fetched: Some(l1),
                applied: Some(l1),
                held: None,
            })],
        )
        .unwrap();
    let lr = if removal {
        remove(&mut l, &secret.created["$x"]);
        l.store().reader().canon_head().unwrap().unwrap()
    } else {
        doc(
            &mut l,
            "w2",
            "Local",
            "A local landing the hub has not seen.",
        );
        land(&mut l, "w2")
    };
    assert_ne!(lr, l1);
    tag(&mut l, "v1.0.0");

    // fetch the hub's canon from the holder, then pull with a take
    let snap = hub.snapshot().unwrap();
    snap.write_history(
        canon,
        p2,
        Some(l1),
        &BTreeSet::<ObjectKey>::new(),
        File::create(at("fetch")).unwrap(),
    )
    .unwrap();
    drop(snap);
    let target = FetchTarget {
        remote: "origin".into(),
        url: HUB_URL.into(),
        purpose: canon,
        root: p2,
        view: None,
    };
    sync_fetch::fetch(&mut l, &files(&[&at("fetch")]), &target).unwrap();
    let puller = Session {
        actor: "human:puller".into(),
        run: None,
        role: Role::Writer,
        kind: SessionKind::Human,
    };
    let out = sync_replay::pull(
        &mut l,
        &puller,
        &PullRequest {
            remote: "origin".into(),
            hub: HubState {
                repo_id: Some(repo),
                canon: Some(p2),
            },
            take: true,
            strict: false,
        },
    )
    .unwrap();
    assert_eq!(out.status, PULLED, "{out:?}");
    assert_eq!(out.replaced, Some(lr.to_string()));
    assert_eq!(l.store().reader().canon_head().unwrap(), Some(p2));
    doc(&mut l, "w3", "Next", "Work on the hub's canon.");
    let n = land(&mut l, "w3");
    assert_eq!(l.store().reader().landing(&n).unwrap().prev, Some(p2));
    l.close().unwrap();
    let push = at("push");
    export(&ld, canon, n, Some(p2), &push);
    RetainedRemoval {
        dir,
        hub,
        p2,
        lr,
        n,
        push,
    }
}

/// The refs of the holder at `dir` whose names start with `prefix`.
fn holder_refs(dir: &Path, prefix: &str) -> Vec<(String, Vec<u8>)> {
    let raw = Rdy::open_holder(dir).unwrap();
    raw.store().reader().refs_with_prefix(prefix).unwrap()
}

/// Fix round 3 (final review, D-KE83X): after a tagged removal and a take, an incremental push
/// carries the removal's proof, whose request names a version the hub holds below the push. The
/// proof brings its human landing `lr` and that landing's tag `v1.0.0`; the extend names
/// `v1.0.0` at `lr` in its batch, as a fetch of the same history into a project takes it.
#[test]
fn scc6_retained_removal_tag_lands_with_its_push() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = retained_removal(true, false);
    let h = &w.hub;
    assert!(tag_names(&h.snapshot().unwrap()).is_empty());
    let s = h.snapshot().unwrap();
    let c = check(&s, &[&w.push]).unwrap();
    let carried = |kind: u8, hash: Hash| c.facts().objects.contains(&ObjectKey { kind, hash });
    assert!(
        carried(rdy_store::kinds::LANDING, w.lr),
        "the removal's proof brings its human landing"
    );
    assert!(
        c.facts()
            .objects
            .iter()
            .any(|k| k.kind == rdy_store::kinds::TAG),
        "the push carries the tag"
    );
    assert_eq!(
        h.move_canon(&c, CanonMove::Extend, Some(w.p2)).unwrap(),
        moved(w.n)
    );
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v1.0.0".to_string(), w.lr)]
    );
    drop((s, c));
    h.fsck().unwrap();
    let RetainedRemoval { hub, dir, .. } = w;
    hub.close().unwrap();
    drop(dir);
}

/// Fix round 3: the same push when the hub names `v1.0.0` at `p2` already is `E_TAG_EXISTS`,
/// and the move writes nothing: canon, the tags, the move refs, the pushed landings and the
/// removal stay as they were.
#[test]
fn scc6_retained_removal_tag_with_a_held_name_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = retained_removal(true, true);
    let h = &w.hub;
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v1.0.0".to_string(), w.p2)]
    );
    let s = h.snapshot().unwrap();
    let c = check(&s, &[&w.push]).unwrap();
    let e = h.move_canon(&c, CanonMove::Extend, Some(w.p2)).unwrap_err();
    assert_eq!(e.code, "E_TAG_EXISTS", "{e:#?}");
    let after = h.snapshot().unwrap();
    assert_eq!(after.canon(), Some(w.p2));
    assert_eq!(tag_names(&after), [("v1.0.0".to_string(), w.p2)]);
    assert!(after.view_heads().is_ok(), "no removal ran");
    drop((after, c));
    assert!(s.view_heads().is_ok(), "no removal ran");
    drop(s);
    assert!(holds_none(
        h,
        &[
            ObjectKey {
                kind: rdy_store::kinds::LANDING,
                hash: w.lr,
            },
            ObjectKey {
                kind: rdy_store::kinds::LANDING,
                hash: w.n,
            },
        ]
    ));
    h.fsck().unwrap();
    let RetainedRemoval { hub, dir, .. } = w;
    hub.close().unwrap();
    let at = dir.path().join("hub");
    assert!(holder_refs(&at, "held/").is_empty());
    assert!(holder_refs(&at, rdy_store::hub_canon::REPLACED_REF).is_empty());
    let raw = Rdy::open_holder(&at).unwrap();
    let mut applies = 0;
    raw.store()
        .reader()
        .for_each_object_of(rdy_store::kinds::REDACTION_APPLY, |_| {
            applies += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(applies, 0, "the holder took no removal");
    drop(raw);
    drop(dir);
}

/// Fix round 3: a plain incremental push after a take, with no removal, crosses no held
/// boundary: the retained tagged landing `lr` stays L's, the push carries no tag, and the extend
/// names nothing new while the hub names `v1.0.0` at `p2`.
#[test]
fn scc6_plain_push_after_a_take_names_no_retained_tag() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = retained_removal(false, true);
    let h = &w.hub;
    let s = h.snapshot().unwrap();
    let c = check(&s, &[&w.push]).unwrap();
    assert!(!c.facts().objects.contains(&ObjectKey {
        kind: rdy_store::kinds::LANDING,
        hash: w.lr,
    }));
    assert_eq!(
        h.move_canon(&c, CanonMove::Extend, Some(w.p2)).unwrap(),
        moved(w.n)
    );
    assert_eq!(
        tag_names(&h.snapshot().unwrap()),
        [("v1.0.0".to_string(), w.p2)]
    );
    drop((s, c));
    h.fsck().unwrap();
    let RetainedRemoval { hub, dir, .. } = w;
    hub.close().unwrap();
    drop(dir);
}

// ---------------------------------------------------------------------------------------------
// landing facts and signature contexts of a checked push, before the move

/// A signature of `subject` by an agent; its bytes are not checked here.
fn loose_signature(subject: Hash, statement: &[u8]) -> rdy_adapter::history::Signature {
    rdy_adapter::history::Signature {
        subject,
        namespace: "rdy-approval-v1".into(),
        statement: statement.to_vec(),
        sig: b"not checked here".to_vec(),
        signed_by: Provenance {
            actor: "agent:s".into(),
            run: None,
            role: Role::Approver,
            at_ms: 7,
        },
    }
}

/// The context and check of every signature of `facts`, read by `context`.
fn reports(
    facts: &rdy_adapter::history::LandingFacts,
    mut context: impl FnMut(
        &rdy_adapter::history::Signature,
    ) -> Result<rdy_adapter::signatures::CheckContext, RdyError>,
) -> Vec<(
    rdy_adapter::signatures::CheckContext,
    rdy_adapter::signatures::SignatureCheck,
)> {
    facts
        .signatures
        .iter()
        .map(|s| {
            let ctx = context(&s.record).unwrap();
            let check = rdy_adapter::signatures::check_signature(&s.record, &ctx, None);
            (ctx, check)
        })
        .collect()
}

/// A hub reads the facts and signature contexts of the landings of a push while they are only in
/// its checked quarantine: they equal what the stored reads give once the push has moved in. The
/// order follows the input, an unknown hash fails as the stored read fails, and a quarantine
/// checked on another snapshot or holder is refused as the landing check refuses it.
#[test]
fn pql_pushed_reads_equal_the_stored_reads_after_the_move() {
    let _clock = rdy_engine::pin_clock(AT);
    let c = checked();
    // l2 is signed twice, l1 not at all
    let mut r = Rdy::open(c.dir.path()).unwrap();
    for statement in [&b"x"[..], b"y"] {
        r.store_mut()
            .put_signature(&loose_signature(c.l2, statement))
            .unwrap();
    }
    r.seal_open().unwrap();
    let repo = repo_of(&r);
    r.close().unwrap();
    let first = c.dir.path().join("first.rdysync");
    export_canon(c.dir.path(), c.l2, None, &first);
    let unknown = Hash::of(b"no such landing");

    let hub = tempfile::tempdir().unwrap();
    let h = StoreHandle::create_holder(hub.path(), repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let q = check(&s0, &[&first]).unwrap();
    // the stored read does not see the quarantine
    assert_eq!(s0.landings(&[c.l2]).unwrap_err().code, "E_NOT_FOUND");
    let got = landings_pushed(&s0, &q, &[c.l2, c.l1, c.l2]).unwrap();
    assert_eq!(
        got.iter().map(|f| f.hash).collect::<Vec<_>>(),
        vec![c.l2, c.l1]
    );
    assert_eq!(got[0].signatures.len(), 2);
    assert!(got[1].signatures.is_empty());
    assert_eq!(
        landings_pushed(&s0, &q, &[c.l1, c.l2]).unwrap(),
        vec![got[1].clone(), got[0].clone()]
    );
    assert_eq!(landings_pushed(&s0, &q, &[]).unwrap(), vec![]);
    let pushed_unknown = landings_pushed(&s0, &q, &[c.l1, unknown]).unwrap_err();
    let pushed_reports: Vec<_> = got
        .iter()
        .map(|f| reports(f, |g| context_pushed(&s0, &q, g)))
        .collect();
    assert_eq!(pushed_reports[0].len(), 2);
    assert!(pushed_reports[1].is_empty());
    // the stored read of a signature of a landing only in the push does not find its subject
    let s0_ctx = s0.check_context(&got[0].signatures[0].record).unwrap();
    assert_ne!(s0_ctx, pushed_reports[0][0].0);

    // the move, then the stored reads
    assert_eq!(
        h.move_canon(&q, CanonMove::Seed, None).unwrap(),
        moved(c.l2)
    );
    let s1 = h.snapshot().unwrap();
    assert_eq!(s1.landings(&[c.l2, c.l1, c.l2]).unwrap(), got);
    let stored_unknown = s1.landings(&[c.l1, unknown]).unwrap_err();
    assert_eq!(
        (
            pushed_unknown.code,
            &pushed_unknown.message,
            &pushed_unknown.fix
        ),
        (
            stored_unknown.code,
            &stored_unknown.message,
            &stored_unknown.fix
        )
    );
    let stored_reports: Vec<_> = got
        .iter()
        .map(|f| reports(f, |g| s1.check_context(g)))
        .collect();
    assert_eq!(pushed_reports, stored_reports);

    // a quarantine checked on another snapshot is refused, as the landing check refuses it
    let want = pushed_check(&s1, &q, c.l2, &c.advisory).unwrap_err();
    assert_eq!(want.code, "E_BAD_INPUT");
    let e = landings_pushed(&s1, &q, &[c.l2]).unwrap_err();
    assert_eq!(
        (e.code, &e.message, &e.fix),
        (want.code, &want.message, &want.fix)
    );
    let e = context_pushed(&s1, &q, &got[0].signatures[0].record).unwrap_err();
    assert_eq!(
        (e.code, &e.message, &e.fix),
        (want.code, &want.message, &want.fix)
    );
    // and so is one checked on another holder of another repo
    let other = tempfile::tempdir().unwrap();
    let h2 = StoreHandle::create_holder(other.path(), RepoId::new()).unwrap();
    let s2 = h2.snapshot().unwrap();
    let want = pushed_check(&s2, &q, c.l2, &c.advisory).unwrap_err();
    let e = landings_pushed(&s2, &q, &[c.l2]).unwrap_err();
    assert_eq!(
        (e.code, &e.message, &e.fix),
        (want.code, &want.message, &want.fix)
    );
    let e = context_pushed(&s2, &q, &got[0].signatures[0].record).unwrap_err();
    assert_eq!(
        (e.code, &e.message, &e.fix),
        (want.code, &want.message, &want.fix)
    );
    drop((s1, s2));
    h2.close().unwrap();
    h.close().unwrap();
}

/// A push that extends a seeded holder: a landing the holder stores reads as the stored read
/// gives it, beside a landing only in the push, in input order.
#[test]
fn pql_pushed_landings_mix_stored_and_pushed() {
    let _clock = rdy_engine::pin_clock(AT);
    let c = checked();
    let r = Rdy::open(c.dir.path()).unwrap();
    let repo = repo_of(&r);
    r.close().unwrap();
    let at_l1 = c.dir.path().join("l1.rdysync");
    export_canon(c.dir.path(), c.l1, None, &at_l1);
    let next = c.dir.path().join("next.rdysync");
    export_canon(c.dir.path(), c.l2, Some(c.l1), &next);
    let hub = tempfile::tempdir().unwrap();
    let h = StoreHandle::create_holder(hub.path(), repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let q1 = check(&s0, &[&at_l1]).unwrap();
    assert_eq!(
        h.move_canon(&q1, CanonMove::Seed, None).unwrap(),
        moved(c.l1)
    );
    let s1 = h.snapshot().unwrap();
    let q2 = check(&s1, &[&next]).unwrap();
    let got = landings_pushed(&s1, &q2, &[c.l2, c.l1]).unwrap();
    assert_eq!(got[1], s1.landings(&[c.l1]).unwrap()[0]);
    // a push-free input reads as the stored read
    assert_eq!(
        landings_pushed(&s1, &q2, &[c.l1]).unwrap(),
        s1.landings(&[c.l1]).unwrap()
    );
    assert_eq!(
        h.move_canon(&q2, CanonMove::Extend, Some(c.l1)).unwrap(),
        moved(c.l2)
    );
    let s2 = h.snapshot().unwrap();
    assert_eq!(s2.landings(&[c.l2, c.l1]).unwrap(), got);
    drop((s0, s1, s2));
    h.close().unwrap();
}

/// A held chain: the hub seeds `l1`, then holds `l2` under `held/`. A check of the stored head
/// `l2` reads the held landing's facts as the stored read gives them once the chain moves in.
#[test]
fn hl1_stored_head_check_reads_its_held_chain_landings() {
    let _clock = rdy_engine::pin_clock(AT);
    let c = checked();
    let r = Rdy::open(c.dir.path()).unwrap();
    let repo = repo_of(&r);
    r.close().unwrap();
    let at_l1 = c.dir.path().join("l1.rdysync");
    export_canon(c.dir.path(), c.l1, None, &at_l1);
    let next = c.dir.path().join("next.rdysync");
    export_canon(c.dir.path(), c.l2, Some(c.l1), &next);
    let hub = tempfile::tempdir().unwrap();
    let h = StoreHandle::create_holder(hub.path(), repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let q1 = check(&s0, &[&at_l1]).unwrap();
    assert_eq!(
        h.move_canon(&q1, CanonMove::Seed, None).unwrap(),
        moved(c.l1)
    );
    let s1 = h.snapshot().unwrap();
    let q2 = check(&s1, &[&next]).unwrap();
    assert_eq!(
        h.move_canon(&q2, CanonMove::Hold, Some(c.l1)).unwrap(),
        moved(c.l2)
    );
    let s2 = h.snapshot().unwrap();
    let stored = s2.check_stored_head(c.l2).unwrap();
    let got = landings_pushed(&s2, &stored, &[c.l2, c.l1]).unwrap();
    assert_eq!(
        got.iter().map(|f| f.hash).collect::<Vec<_>>(),
        vec![c.l2, c.l1]
    );
    assert_eq!(
        h.move_canon(&stored, CanonMove::Extend, Some(c.l1))
            .unwrap(),
        moved(c.l2)
    );
    let s3 = h.snapshot().unwrap();
    assert_eq!(s3.landings(&[c.l2, c.l1]).unwrap(), got);
    drop((s0, s1, s2, s3, q1, q2, stored));
    h.close().unwrap();
}

/// The (name, landing) of each row of a tag read.
fn tag_rows(rows: &[(Hash, rdy_adapter::Tag)]) -> Vec<(String, Hash)> {
    rows.iter()
        .map(|(_, t)| (t.name.clone(), t.landing))
        .collect()
}

/// A push's carried tags are the versions it adds: each with the landing its tag names in the
/// pushed history, read before the move, and equal to the rows the stored tag read gives for
/// them once the push has moved in, in the same order. A tag the holder already names, at the
/// same landing, is not carried.
#[test]
fn pqt_pushed_tags_are_the_new_versions_with_their_landings() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = tag_world();
    // P's whole history at p2: v1.0.0 at p1 and v2.0.0 at p2
    let whole = w.dir.path().join("whole.rdysync");
    export(
        &w.dir.path().join("p"),
        StreamPurpose::CanonHistory,
        w.p2,
        None,
        &whole,
    );

    // a seed of the whole history carries both, oldest version first
    let a = StoreHandle::create_holder(&w.dir.path().join("a"), w.repo).unwrap();
    let s0 = a.snapshot().unwrap();
    let q = check(&s0, &[&whole]).unwrap();
    assert!(s0.tags().unwrap().is_empty());
    let got = tags_pushed(&s0, &q).unwrap();
    assert_eq!(
        tag_rows(&got),
        [("v1.0.0".to_string(), w.p1), ("v2.0.0".to_string(), w.p2)]
    );
    // the read is stable
    assert_eq!(tags_pushed(&s0, &q).unwrap(), got);
    assert_eq!(
        a.move_canon(&q, CanonMove::Seed, None).unwrap(),
        moved(w.p2)
    );
    let s1 = a.snapshot().unwrap();
    assert_eq!(s1.tags().unwrap(), got);
    drop((s0, q, s1));
    a.close().unwrap();

    // on a holder that names v1.0.0 at p1, the same history carries only v2.0.0
    let b = StoreHandle::create_holder(&w.dir.path().join("b"), w.repo).unwrap();
    let s0 = b.snapshot().unwrap();
    let c1 = check(&s0, &[&w.e1]).unwrap();
    assert_eq!(
        tag_rows(&tags_pushed(&s0, &c1).unwrap()),
        [("v1.0.0".to_string(), w.p1)]
    );
    assert_eq!(
        b.move_canon(&c1, CanonMove::Seed, None).unwrap(),
        moved(w.p1)
    );
    let s1 = b.snapshot().unwrap();
    let q = check(&s1, &[&whole]).unwrap();
    let got = tags_pushed(&s1, &q).unwrap();
    assert_eq!(tag_rows(&got), [("v2.0.0".to_string(), w.p2)]);
    assert_eq!(
        b.move_canon(&q, CanonMove::Extend, Some(w.p1)).unwrap(),
        moved(w.p2)
    );
    let s2 = b.snapshot().unwrap();
    let new: Vec<_> = s2
        .tags()
        .unwrap()
        .into_iter()
        .filter(|(h, _)| !s1.tags().unwrap().iter().any(|(g, _)| g == h))
        .collect();
    assert_eq!(new, got);
    // a push that adds no version carries none: here the same history again
    let again = check(&s2, &[&whole]).unwrap();
    assert_eq!(tags_pushed(&s2, &again).unwrap(), vec![]);
    drop((s0, c1, s1, q, s2, again));
    b.close().unwrap();
}

/// A push with no tag carries none; a held chain's tags are carried by the push that names the
/// held head, as its extend takes them.
#[test]
fn pqt_pushed_tags_empty_and_held_chain() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = world();
    let h = w.holder("hub");
    let s0 = h.snapshot().unwrap();
    let c1 = check(&s0, &[&w.e1]).unwrap();
    assert_eq!(tags_pushed(&s0, &c1).unwrap(), vec![]);
    assert_eq!(
        h.move_canon(&c1, CanonMove::Seed, None).unwrap(),
        moved(w.p1)
    );
    let s1 = h.snapshot().unwrap();
    let c2 = check(&s1, &[&w.e2]).unwrap();
    assert_eq!(tags_pushed(&s1, &c2).unwrap(), vec![]);
    // a view push carries none
    let v = check(&s1, &[&w.v1]).unwrap();
    assert_eq!(tags_pushed(&s1, &v).unwrap(), vec![]);
    drop((s0, c1, s1, c2, v));
    h.close().unwrap();

    let t = tag_world();
    let h = StoreHandle::create_holder(&t.dir.path().join("hub"), t.repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let c1 = check(&s0, &[&t.e1]).unwrap();
    assert_eq!(
        h.move_canon(&c1, CanonMove::Seed, None).unwrap(),
        moved(t.p1)
    );
    let s1 = h.snapshot().unwrap();
    let c2 = check(&s1, &[&t.e2]).unwrap();
    assert_eq!(
        tag_rows(&tags_pushed(&s1, &c2).unwrap()),
        [("v2.0.0".to_string(), t.p2)]
    );
    assert_eq!(
        h.move_canon(&c2, CanonMove::Hold, Some(t.p1)).unwrap(),
        moved(t.p2)
    );
    let s2 = h.snapshot().unwrap();
    let stored = s2.check_stored_head(t.p2).unwrap();
    let got = tags_pushed(&s2, &stored).unwrap();
    assert_eq!(tag_rows(&got), [("v2.0.0".to_string(), t.p2)]);
    assert_eq!(
        h.move_canon(&stored, CanonMove::Extend, Some(t.p1))
            .unwrap(),
        moved(t.p2)
    );
    assert_eq!(h.snapshot().unwrap().tags().unwrap()[1..], got[..]);
    drop((s0, c1, s1, c2, s2, stored));
    h.close().unwrap();
}

/// A version names one landing for good: a push whose tag names a version the holder names at
/// another landing moves no tag, and the read refuses it with the move's own `E_TAG_EXISTS`.
/// A quarantine checked on another snapshot or holder is refused as `pushed_landings` refuses it.
#[test]
fn pqt_pushed_tags_refuse_a_moved_version_and_another_snapshot() {
    let _clock = rdy_engine::pin_clock(AT);
    let w = tag_world();
    let h = StoreHandle::create_holder(&w.dir.path().join("hub"), w.repo).unwrap();
    let s0 = h.snapshot().unwrap();
    let c1 = check(&s0, &[&w.e1]).unwrap();
    h.move_canon(&c1, CanonMove::Seed, None).unwrap();
    let s1 = h.snapshot().unwrap();
    let c2 = check(&s1, &[&w.e2]).unwrap();
    h.move_canon(&c2, CanonMove::Extend, Some(w.p1)).unwrap();
    let s2 = h.snapshot().unwrap();
    // Q's push names v2.0.0 at q2; the hub names it at p2
    let cq = check(&s2, &[&w.eq]).unwrap();
    let e = tags_pushed(&s2, &cq).unwrap_err();
    assert_eq!(e.code, "E_TAG_EXISTS", "{e:#?}");
    let m = h.move_canon(&cq, CanonMove::Force, Some(w.p2)).unwrap_err();
    assert_eq!((e.code, &e.message), (m.code, &m.message));

    // another snapshot of the same holder
    let want = landings_pushed(&s2, &c2, &[w.p2]).unwrap_err();
    assert_eq!(want.code, "E_BAD_INPUT");
    let e = tags_pushed(&s2, &c2).unwrap_err();
    assert_eq!(
        (e.code, &e.message, &e.fix),
        (want.code, &want.message, &want.fix)
    );
    // another holder of another repo
    let other = tempfile::tempdir().unwrap();
    let h2 = StoreHandle::create_holder(other.path(), RepoId::new()).unwrap();
    let s3 = h2.snapshot().unwrap();
    let want = landings_pushed(&s3, &cq, &[w.q2]).unwrap_err();
    let e = tags_pushed(&s3, &cq).unwrap_err();
    assert_eq!(
        (e.code, &e.message, &e.fix),
        (want.code, &want.message, &want.fix)
    );
    drop((s0, c1, s1, c2, s2, cq, s3));
    h2.close().unwrap();
    h.close().unwrap();
}

// ---------------------------------------------------------------------------------------------
// FAC-1339 item 2: a holder refuses a push whose chain breaks the chain rules

/// A project whose canon breaks the chain rules (ISSUE-7907): view `v` writes `c`, then `d` on
/// top of it, and view `w` replays `c` alone and lands it (`t1`). `v` then lands `d` (`t2`),
/// which depends on `c`, and no landing carries `c`. Two good chains stand on `t1` beside it.
/// The engine refuses to propose or land `d` since D-NV9BT, and a store written before can still
/// hold such a landing, so `t2` is written through the store, which checks no dependency.
struct Broken {
    dir: tempfile::TempDir,
    repo: RepoId,
    t1: Hash,
    /// the bad landing, on `t1`
    t2: Hash,
    /// the head of view `late`, which stands on `t2`
    view_head: Hash,
    view_root: Hash,
    /// a good landing on `t1`
    g2: Hash,
    /// another good landing on `t1`
    k2: Hash,
    /// the refusal of a push whose head is `t2`
    text: String,
}

impl Broken {
    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// The fix of a structural refusal, the take's.
const BROKEN_CHAIN_HINT: &str = "upload the history as its source project exported it";

fn broken() -> Broken {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let mut p = project(&at("p"));
    let repo = repo_of(&p);
    let w = doc(&mut p, "w0", "Canon", "The hub keeps one canon.");
    let prose = w.created["$p"].clone();
    land(&mut p, "w0");
    let reword = |b: &str| json!([{"op": "update", "id": prose, "body": b}]);
    let c = write_j(&mut p, "v", reword("first rewording")).change;
    let d = write_j(&mut p, "v", reword("second rewording")).change;
    p.view_create(&session(Role::Writer), "w", None, false)
        .unwrap();
    p.view_replay(&session(Role::Writer), "w", std::slice::from_ref(&c))
        .unwrap();
    let t1 = land(&mut p, "w");
    p.close().unwrap();
    copy_dir(&at("p"), &at("g"));
    copy_dir(&at("p"), &at("k"));

    let mut p = Rdy::open(&at("p")).unwrap();
    let (c, d): (Hash, Hash) = (c.parse().unwrap(), d.parse().unwrap());
    let by = session(Role::Approver).provenance();
    let store = p.store_mut();
    let version = store
        .propose_changes("v", "v", Some("test summary"), by.clone(), vec![d], None)
        .unwrap();
    let t2 = store
        .land_atomic(LandRequest {
            proposal: version,
            accept: None,
            approver: by,
            alt: None,
            relay: None,
            evidence: None,
            assessment: None,
        })
        .unwrap()
        .landing;
    p.invalidate();
    {
        let reader = p.store().reader();
        assert_eq!(reader.landing(&t2).unwrap().changes, [d]);
        assert_eq!(reader.change(&d).unwrap().deps, [c]);
        assert!(!reader.landing(&t1).unwrap().changes.contains(&c));
    }
    write_j(&mut p, "late", reword("a view on top of the bad landing"));
    let view_head = view_head_of(&p, "late");
    let mut view_root = view_head;
    while let Some(prev) = p.store().reader().view_op(&view_root).unwrap().prev {
        view_root = prev;
    }
    p.close().unwrap();

    let other = |name: &str, view: &str, title: &str| {
        let mut r = Rdy::open(&at(name)).unwrap();
        doc(&mut r, view, title, "Another machine landed this.");
        let head = land(&mut r, view);
        r.close().unwrap();
        head
    };
    let g2 = other("g", "n", "Next");
    let k2 = other("k", "m", "Meanwhile");

    let canon = StreamPurpose::CanonHistory;
    export(&at("p"), canon, t1, None, &at("e1"));
    export(&at("p"), canon, t2, Some(t1), &at("e2"));
    export(&at("p"), canon, t2, None, &at("e2-full"));
    export(&at("g"), canon, g2, None, &at("g-full"));
    export(&at("g"), canon, g2, Some(t1), &at("g-next"));
    export(&at("k"), canon, k2, None, &at("k-full"));
    export(
        &at("p"),
        StreamPurpose::ViewHistory,
        view_head,
        None,
        &at("view"),
    );
    let text = format!(
        "landing:{t2}: change {d} of landing {t2} depends on {c}, which is not landed at or \
         before it"
    );
    Broken {
        dir,
        repo,
        t1,
        t2,
        view_head,
        view_root,
        g2,
        k2,
        text,
    }
}

/// A holder's log end, refs and index.
type Held = (
    rdy_store::segment::Location,
    Vec<(String, Vec<u8>)>,
    rdy_store::index::IndexDump,
);

fn held(dir: &Path) -> Held {
    let r = Rdy::open_holder(dir).unwrap();
    let store = r.store();
    let out = (
        store.log_end(),
        store.reader().refs_with_prefix("").unwrap(),
        store.index_dump_for_tests().unwrap(),
    );
    r.close().unwrap();
    out
}

fn holder_checks(dir: &Path) -> Result<(), String> {
    let r = Rdy::open_holder(dir).unwrap();
    let out = r.store().reader().check_holder();
    r.close().unwrap();
    out.map(|_| ()).map_err(|e| e.to_string())
}

/// Checks the push `file` against the holder at `dir` and makes move `m` of it from the tip the
/// holder has; the error is the check's or the move's, and says which.
fn push(dir: &Path, file: &Path, m: CanonMove) -> Result<Moved, (&'static str, Box<RdyError>)> {
    let h = StoreHandle::open_holder(dir).unwrap();
    let snap = h.snapshot().unwrap();
    let expected = match &m {
        CanonMove::SetViewHead { .. } => None,
        _ => snap.canon(),
    };
    let out = match check(&snap, &[file]) {
        Err(e) => Err(("check", e.into())),
        Ok(q) => h
            .move_canon(&q, m, expected)
            .map_err(|e| ("move", e.into())),
    };
    drop(snap);
    h.close().unwrap();
    out
}

/// A holder of `b`'s repo at `name`, seeded with the push `seed` if there is one.
fn broken_holder(b: &Broken, name: &str, seed: Option<&str>) -> PathBuf {
    let dir = b.at(name);
    StoreHandle::create_holder(&dir, b.repo)
        .unwrap()
        .close()
        .unwrap();
    if let Some(file) = seed {
        push(&dir, &b.at(file), CanonMove::Seed).unwrap();
    }
    dir
}

/// The push `file` is refused at the check with the chain rules' own text, and the holder is as
/// it was.
fn assert_broken_push_refused(dir: &Path, file: &Path, m: CanonMove, text: &str) {
    let before = held(dir);
    match push(dir, file, m) {
        Err(("check", e)) => assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            ("E_BAD_RECORD", text, BROKEN_CHAIN_HINT)
        ),
        other => panic!("the check did not refuse the push: {other:?}"),
    }
    assert_eq!(held(dir), before, "a refused push writes nothing");
    assert_eq!(holder_checks(dir), Ok(()));
}

#[test]
fn fac1339_m1_a_seed_of_a_broken_chain_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let h = broken_holder(&b, "hub", None);
    assert_broken_push_refused(&h, &b.at("e2-full"), CanonMove::Seed, &b.text);
}

#[test]
fn fac1339_m2_an_extend_of_a_broken_chain_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let h = broken_holder(&b, "hub", Some("e1"));
    assert_broken_push_refused(&h, &b.at("e2"), CanonMove::Extend, &b.text);
}

#[test]
fn fac1339_m3_a_force_to_a_broken_chain_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let h = broken_holder(&b, "hub", Some("g-full"));
    assert_broken_push_refused(&h, &b.at("e2-full"), CanonMove::Force, &b.text);
}

#[test]
fn fac1339_m4_a_hold_of_a_broken_chain_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let h = broken_holder(&b, "hub", Some("e1"));
    assert_broken_push_refused(&h, &b.at("e2"), CanonMove::Hold, &b.text);
}

/// A pin: the four moves of good pushes pass, before the change and after it.
#[test]
fn fac1339_m5_a_good_push_passes_on_each_move() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let good = |h: &Path, file: &str, m: CanonMove, head: Hash| {
        assert_eq!(push(h, &b.at(file), m).unwrap(), moved(head));
        assert_eq!(holder_checks(h), Ok(()));
    };
    let h = broken_holder(&b, "seed", None);
    good(&h, "g-full", CanonMove::Seed, b.g2);
    let h = broken_holder(&b, "extend", Some("e1"));
    good(&h, "g-next", CanonMove::Extend, b.g2);
    let h = broken_holder(&b, "force", Some("g-full"));
    good(&h, "k-full", CanonMove::Force, b.k2);
    let h = broken_holder(&b, "hold", Some("e1"));
    good(&h, "g-next", CanonMove::Hold, b.g2);
}

/// M9, a pin: a set view head is not checked, so a view on the bad landing still moves.
/// M11: its push stores the bad landing, and the canon push that carries it again is still
/// refused.
#[test]
fn fac1339_m9_m11_a_view_moves_and_the_canon_push_after_it_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let h = broken_holder(&b, "hub", Some("e1"));
    let set = CanonMove::SetViewHead {
        name: "late".into(),
        root: b.view_root,
    };
    assert_eq!(push(&h, &b.at("view"), set).unwrap(), moved(b.view_head));
    let r = Rdy::open_holder(&h).unwrap();
    assert!(
        r.store()
            .reader()
            .has_kind(rdy_store::kinds::LANDING, &b.t2)
            .unwrap(),
        "the view push stored the bad landing"
    );
    r.close().unwrap();
    assert_eq!(holder_checks(&h), Ok(()));
    assert_broken_push_refused(&h, &b.at("e2"), CanonMove::Extend, &b.text);
    let r = Rdy::open_holder(&h).unwrap();
    assert_eq!(r.store().reader().canon_head().unwrap(), Some(b.t1));
    r.close().unwrap();
}

/// M7: a pushed history that carries a removal is checked by the same rule. The check reads no
/// dependencies of a change whose content a removal took.
#[test]
fn fac1339_m7_a_history_with_a_removal_keeps_the_chain_rules() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    // on top of `tip` in project `from`: a secret block, landed, then removed; returns the
    // removal landing and whether the removal took the content of `probe`
    let removal = |from: &str, target: Option<&str>, probe: Option<Hash>| {
        let mut r = Rdy::open(&b.at(from)).unwrap();
        let target = match target {
            Some(t) => t.to_string(),
            None => {
                let w = doc(&mut r, "work", "Secret", "The launch code is ZEBRA-7731.");
                land(&mut r, "work");
                w.created["$p"].clone()
            }
        };
        remove(&mut r, &target);
        let tip = r.store().reader().canon_head().unwrap().unwrap();
        let taken = probe.is_some_and(|c| {
            removed_in(
                &r,
                &ObjectKey {
                    kind: rdy_store::kinds::CHANGE,
                    hash: c,
                },
            )
        });
        r.close().unwrap();
        (tip, taken)
    };
    let canon = StreamPurpose::CanonHistory;

    // a bad chain, with the removal of another block: the same code and text
    copy_dir(&b.at("p"), &b.at("p-bad"));
    let (tip, _) = removal("p-bad", None, None);
    export(&b.at("p-bad"), canon, tip, Some(b.t1), &b.at("bad"));
    let h = broken_holder(&b, "hub-bad", Some("e1"));
    let text = b
        .text
        .replacen(&format!("landing:{}", b.t2), &format!("landing:{tip}"), 1);
    assert_broken_push_refused(&h, &b.at("bad"), CanonMove::Extend, &text);

    // a good chain with a removal still moves
    let (tip, _) = removal("g", None, None);
    export(&b.at("g"), canon, tip, Some(b.t1), &b.at("good"));
    let h = broken_holder(&b, "hub-good", Some("e1"));
    assert_eq!(
        push(&h, &b.at("good"), CanonMove::Extend).unwrap(),
        moved(tip)
    );
    assert_eq!(holder_checks(&h), Ok(()));

    // a removal that takes the bad change itself: the batch check, as the take, reads no
    // dependency of it, so there is no refusal
    let r = Rdy::open(&b.at("p")).unwrap();
    let bad = r.store().reader().landing(&b.t2).unwrap().changes[0];
    let ops = r.store().reader().change(&bad).unwrap().ops.clone();
    let block = match &ops[..] {
        [rdy_model::Op::Update { block, .. }] => block.id.to_string(),
        other => panic!("{other:?}"),
    };
    r.close().unwrap();
    copy_dir(&b.at("p"), &b.at("p-gone"));
    let (tip, taken) = removal("p-gone", Some(&block), Some(bad));
    assert!(taken, "the removal took the bad change");
    export(&b.at("p-gone"), canon, tip, Some(b.t1), &b.at("gone"));
    let h = broken_holder(&b, "hub-gone", Some("e1"));
    assert_eq!(
        push(&h, &b.at("gone"), CanonMove::Extend).unwrap(),
        moved(tip)
    );
}

// FAC-1339 item 2, fix round: the check reads each landing that is not on canon, also when the
// push holds no record of it

/// The canon push of `root` from the project at `from`, as a client makes it for the holder at
/// `dir`: less the keys that the holder has. Returns the keys it sends.
fn client_push(dir: &Path, from: &Path, root: Hash, out: &Path) -> Vec<ObjectKey> {
    let canon = StreamPurpose::CanonHistory;
    let p = StoreHandle::open(from).unwrap();
    let snap = p.snapshot().unwrap();
    let all = snap
        .write_history(canon, root, None, &BTreeSet::new(), std::io::sink())
        .unwrap();
    let h = StoreHandle::open_holder(dir).unwrap();
    let known: BTreeSet<ObjectKey> = h
        .snapshot()
        .unwrap()
        .has_objects(&all.keys)
        .unwrap()
        .into_iter()
        .filter(|p| p.present)
        .map(|p| p.key)
        .collect();
    h.close().unwrap();
    let file = File::create(out).unwrap();
    let sent = snap.write_history(canon, root, None, &known, file).unwrap();
    drop(snap);
    p.close().unwrap();
    sent.keys
}

fn holds_landing(keys: &[ObjectKey]) -> bool {
    keys.iter().any(|k| k.kind == rdy_store::kinds::LANDING)
}

/// Pushes the view history `file`, which moves no canon.
fn push_view(dir: &Path, file: &Path, root: Hash, head: Hash) {
    let set = CanonMove::SetViewHead {
        name: "late".into(),
        root,
    };
    assert_eq!(push(dir, file, set).unwrap(), moved(head));
}

/// A holder whose view push stored the bad landing, after the seed `seed` if there is one.
fn holder_storing_bad(b: &Broken, name: &str, seed: Option<&str>) -> PathBuf {
    let h = broken_holder(b, name, seed);
    push_view(&h, &b.at("view"), b.view_root, b.view_head);
    h
}

/// The reviewer's sequence for move `m`: the canon push after the view push holds no landing
/// record.
fn assert_stored_bad_landing_refused(seed: Option<&str>, m: CanonMove) {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let h = holder_storing_bad(&b, "hub", seed);
    let sent = client_push(&h, &b.at("p"), b.t2, &b.at("retry"));
    assert!(!holds_landing(&sent), "{sent:?}");
    assert_broken_push_refused(&h, &b.at("retry"), m, &b.text);
}

#[test]
fn fac1339_n1_an_extend_to_a_stored_broken_landing_is_refused() {
    assert_stored_bad_landing_refused(Some("e1"), CanonMove::Extend);
}

#[test]
fn fac1339_n2_a_force_to_a_stored_broken_landing_is_refused() {
    assert_stored_bad_landing_refused(Some("g-full"), CanonMove::Force);
}

#[test]
fn fac1339_n3_a_hold_of_a_stored_broken_landing_is_refused() {
    assert_stored_bad_landing_refused(Some("e1"), CanonMove::Hold);
}

#[test]
fn fac1339_n4_a_seed_of_a_stored_broken_landing_is_refused() {
    assert_stored_bad_landing_refused(None, CanonMove::Seed);
}

/// Moves the bad landing by `m` in the holder at `dir`, as an older rdy could: its chain is
/// stored without the bad change, which no check reads then, and the change is stored after.
fn move_bad_without_its_change(b: &Broken, dir: &Path, m: CanonMove) {
    let p = Rdy::open(&b.at("p")).unwrap();
    let bad = p.store().reader().landing(&b.t2).unwrap().changes[0];
    let (mut rest, mut change) = (vec![], vec![]);
    let origin = rdy_store::segment::Location {
        segment: 0,
        offset: 0,
    };
    p.store()
        .reader()
        .for_each_frame_from(origin, p.store().log_end(), |_, raw, _, payload, _| {
            let kind = rdy_store::codec::logical_kind(raw);
            // only the plan writer writes a plan, and no landing needs one
            if !rdy_store::sync_stream::is_sync_kind(kind) || kind == rdy_store::kinds::PLAN {
                return Ok(());
            }
            let record = (raw, payload.to_vec());
            if Hash::of(payload) == bad {
                change.push(record);
            } else {
                rest.push(record);
            }
            Ok(())
        })
        .unwrap();
    p.close().unwrap();
    assert_eq!(change.len(), 1);
    let store = |records| {
        let mut r = Rdy::open_holder(dir).unwrap();
        r.store_mut().write(records).unwrap();
        r.close().unwrap();
    };
    store(rest);
    let h = StoreHandle::open_holder(dir).unwrap();
    let snap = h.snapshot().unwrap();
    let q = snap.check_stored_head(b.t2).unwrap();
    h.move_canon(&q, m, snap.canon()).unwrap();
    drop(q);
    drop(snap);
    h.close().unwrap();
    store(change);
}

/// A holder whose canon already holds the bad landing.
fn holder_at_bad(b: &Broken, name: &str) -> PathBuf {
    let h = broken_holder(b, name, Some("e1"));
    move_bad_without_its_change(b, &h, CanonMove::Extend);
    h
}

/// The stored head `head` of the holder at `dir` is refused with `text`, and nothing is written.
fn assert_stored_head_refused(dir: &Path, head: Hash, text: &str) {
    let before = held(dir);
    let h = StoreHandle::open_holder(dir).unwrap();
    let snap = h.snapshot().unwrap();
    match snap.check_stored_head(head) {
        Err(e) => assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            ("E_BAD_RECORD", text, BROKEN_CHAIN_HINT)
        ),
        Ok(q) => panic!(
            "the check did not refuse the stored head: {:?}",
            h.move_canon(&q, CanonMove::Extend, snap.canon())
        ),
    }
    drop(snap);
    h.close().unwrap();
    assert_eq!(held(dir), before, "a refused check writes nothing");
}

/// N5: a stored head that is not on canon, also one that an old `held/` ref keeps.
#[test]
fn fac1339_n5_a_stored_broken_head_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let h = holder_storing_bad(&b, "hub", Some("e1"));
    assert_stored_head_refused(&h, b.t2, &b.text);
    let h = broken_holder(&b, "hub-held", Some("e1"));
    move_bad_without_its_change(&b, &h, CanonMove::Hold);
    let kept = format!("held/{}", b.t2);
    assert!(held(&h).1.iter().any(|(name, _)| *name == kept));
    assert_stored_head_refused(&h, b.t2, &b.text);
}

/// A pin: the same sequence with a good landing still moves.
#[test]
fn fac1339_n6_a_stored_good_landing_still_moves() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let mut g = Rdy::open(&b.at("g")).unwrap();
    doc(
        &mut g,
        "late",
        "Later",
        "A view on top of the good landing.",
    );
    let head = view_head_of(&g, "late");
    let mut root = head;
    while let Some(prev) = g.store().reader().view_op(&root).unwrap().prev {
        root = prev;
    }
    g.close().unwrap();
    export(
        &b.at("g"),
        StreamPurpose::ViewHistory,
        head,
        None,
        &b.at("g-view"),
    );
    let h = broken_holder(&b, "hub", Some("e1"));
    push_view(&h, &b.at("g-view"), root, head);
    let sent = client_push(&h, &b.at("g"), b.g2, &b.at("retry"));
    assert!(!holds_landing(&sent), "{sent:?}");
    assert_eq!(
        push(&h, &b.at("retry"), CanonMove::Extend).unwrap(),
        moved(b.g2)
    );
    assert_eq!(holder_checks(&h), Ok(()));
}

/// Project `x`: project `p` with the tag `v1.0.0` on the bad landing and a good landing on top.
fn on_top_of_bad(b: &Broken) -> Hash {
    copy_dir(&b.at("p"), &b.at("x"));
    let mut x = Rdy::open(&b.at("x")).unwrap();
    tag(&mut x, "v1.0.0");
    doc(&mut x, "more", "More", "A good landing on the bad one.");
    let t3 = land(&mut x, "more");
    x.close().unwrap();
    t3
}

/// A pin: canon that already holds the bad landing still extends.
#[test]
fn fac1339_n7_an_extend_of_a_broken_canon_moves() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let t3 = on_top_of_bad(&b);
    let h = holder_at_bad(&b, "hub");
    client_push(&h, &b.at("x"), t3, &b.at("retry"));
    assert_eq!(
        push(&h, &b.at("retry"), CanonMove::Extend).unwrap(),
        moved(t3)
    );
}

/// The same with a push that brings the record of the canon landing again: canon's landings are
/// not read, whatever the push holds.
#[test]
fn fac1339_n7b_an_extend_that_brings_a_canon_landing_again_moves() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let t3 = on_top_of_bad(&b);
    let h = holder_at_bad(&b, "hub");
    export(
        &b.at("x"),
        StreamPurpose::CanonHistory,
        t3,
        Some(b.t1),
        &b.at("again"),
    );
    assert_eq!(
        push(&h, &b.at("again"), CanonMove::Extend).unwrap(),
        moved(t3)
    );
}

/// A pushed history with a removal keeps its plan over a holder that moved: its chain rules are
/// read again, over the canon of the move.
#[test]
fn fac1339_n8_a_removal_push_checked_before_a_repair_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    copy_dir(&b.at("p"), &b.at("x"));
    let mut x = Rdy::open(&b.at("x")).unwrap();
    let w = doc(&mut x, "work", "Secret", "The launch code is ZEBRA-7731.");
    land(&mut x, "work");
    remove(&mut x, &w.created["$p"]);
    let tip = x.store().reader().canon_head().unwrap().unwrap();
    x.close().unwrap();
    export(
        &b.at("x"),
        StreamPurpose::CanonHistory,
        tip,
        Some(b.t1),
        &b.at("removal"),
    );
    let dir = holder_at_bad(&b, "hub");

    let h = StoreHandle::open_holder(&dir).unwrap();
    let snap = h.snapshot().unwrap();
    // canon holds the bad landing, so the check passes
    let q = check(&snap, &[&b.at("removal")]).unwrap();
    // a force back to the landing before it
    let repair = check(&snap, &[&b.at("e1")]).unwrap();
    assert_eq!(
        h.move_canon(&repair, CanonMove::Force, Some(b.t2)).unwrap(),
        moved(b.t1)
    );
    let text = b
        .text
        .replacen(&format!("landing:{}", b.t2), &format!("landing:{tip}"), 1);
    match h.move_canon(&q, CanonMove::Extend, Some(b.t1)) {
        Err(e) => assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            ("E_BAD_RECORD", text.as_str(), BROKEN_CHAIN_HINT)
        ),
        Ok(out) => panic!("the move was not refused: {out:?}"),
    }
    assert_eq!(h.snapshot().unwrap().canon(), Some(b.t1));
    drop(q);
    drop(repair);
    drop(snap);
    h.close().unwrap();
    assert_eq!(holder_checks(&dir), Ok(()));
}

/// A fork of a holder at a tag on the bad landing seeds a stored chain on a holder with no
/// canon: every landing is read.
#[test]
fn fac1339_n9_a_fork_of_a_broken_chain_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let b = broken();
    let t3 = on_top_of_bad(&b);
    let dir = holder_at_bad(&b, "hub");
    client_push(&dir, &b.at("x"), t3, &b.at("retry"));
    assert_eq!(
        push(&dir, &b.at("retry"), CanonMove::Extend).unwrap(),
        moved(t3)
    );
    let h = StoreHandle::open_holder(&dir).unwrap();
    let out = h.snapshot().unwrap().fork_at("v1.0.0", &b.at("fork"));
    let e = out.err().expect("the fork is refused");
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        ("E_BAD_RECORD", b.text.as_str(), BROKEN_CHAIN_HINT)
    );
    assert!(!b.at("fork").exists());
    h.close().unwrap();
}
