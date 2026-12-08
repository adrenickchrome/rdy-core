//! A scope off canon (an old landing, a proposal version, a view) shares canon's blocks and
//! carries canon's graph and lexicon across the blocks that differ, so it holds no private copy
//! of the whole project. Each such scope must equal a build of it from the store alone: the same
//! blocks, the same graph and the same lexicon.
use rdy_engine::coverage::issues_rebuilt_for_tests;
use rdy_engine::tensions::drift::{
    CacheCaps, CacheStats, DRIFT_CACHE_BYTES, DRIFT_CACHE_ENTRIES, drift_cache_caps_for_tests,
    drift_cache_lifetimes_for_tests,
};
use rdy_engine::tensions::set::RetainedOwners;
use rdy_engine::testkit::rebuilt_scope_for_tests;
use rdy_engine::*;
use rdy_model::*;
use serde_json::{Value, json};
use std::sync::Arc;

/// The summary a version is proposed with.
const SUMMARY: &str = "test summary";

fn writer() -> Session {
    Session::human("human:founder".into(), Role::Writer).unwrap()
}

fn approver() -> Session {
    Session::human("human:founder".into(), Role::Approver).unwrap()
}

fn write(r: &mut Rdy, view: &str, ops: Value) -> WriteResult {
    r.write(
        &writer(),
        WriteRequest {
            view: view.into(),
            ops: serde_json::from_value(ops).unwrap(),
            justification: None,
            message: "w".into(),
        },
    )
    .unwrap()
}

/// Proposes view `view`; returns the proposal version's scope text.
fn propose(r: &mut Rdy, view: &str) -> (String, String) {
    let p = r.propose(&writer(), view, "t", Some(SUMMARY)).unwrap();
    let st = r.read();
    let scope = format!("proposal:{}", p.id);
    st.resolve_scope(&scope).unwrap();
    (p.id, scope)
}

/// Proposes and lands view `view`; returns the landing's scope text and the version's.
fn land(r: &mut Rdy, view: &str) -> (String, String) {
    let (id, version) = propose(r, view);
    let landing = r.land(&approver(), &id).unwrap();
    (format!("landing:{landing}"), version)
}

/// A doc of entities and notes that name them, in one write.
fn doc_ops(n: usize) -> Value {
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$d", "fields": {"title": format!("Guide {n}"), "doc_type": "page"}}),
        json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}}),
    ];
    for i in 0..6 {
        ops.push(
            json!({"op": "create", "type": "entity", "id": format!("$e{i}"), "parent": "$s",
            "fields": {"name": format!("Widget {n} {i}")}}),
        );
        ops.push(
            json!({"op": "create", "type": "note", "id": format!("$n{i}"), "parent": "$s",
            "body": format!("The Widget {n} {i} feeds the Gateway `code_{n}_{i}`.")}),
        );
    }
    json!(ops)
}

/// `scope` as `st` reads it, against a build of it from the store alone.
fn assert_matches_rebuild(st: &ReadState, what: &str, scope: &Scope) {
    let m = st.materialized(scope).unwrap();
    let graph = st.graph(scope).unwrap();
    let lexicon = st.lexicon(scope).unwrap();
    let (full, full_graph, full_lexicon) = rebuilt_scope_for_tests(st, scope).unwrap();
    assert!(m.same_as(&full), "{what}: blocks differ from a rebuild");
    assert!(*graph == full_graph, "{what}: graph differs from a rebuild");
    assert!(
        *lexicon == full_lexicon,
        "{what}: lexicon differs from a rebuild"
    );
}

/// The blocks of `scope` that are the very blocks canon holds (shared, not copied).
fn shared_with_canon(st: &ReadState, scope: &Scope) -> (usize, usize) {
    let canon = st.materialized(&Scope::Canon).unwrap();
    let m = st.materialized(scope).unwrap();
    let shared = m
        .iter()
        .filter(|b| {
            let (a, c) = (m.block_arc(&b.id), canon.block_arc(&b.id));
            matches!((a, c), (Some(a), Some(c)) if Arc::ptr_eq(&a, &c))
        })
        .count();
    (shared, m.len())
}

#[test]
fn scopes_off_canon_equal_a_rebuild_and_share_canons_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    // five landings: each adds a doc; the later ones also change and remove blocks of the first
    let first = write(&mut r, "work", doc_ops(0));
    let (mut landings, mut versions) = (vec![], vec![]);
    let (l, v) = land(&mut r, "work");
    landings.push(l);
    versions.push(v);
    for n in 1..5 {
        let e = first.created[&format!("$e{n}")].clone();
        let note = first.created[&format!("$n{n}")].clone();
        let mut ops = doc_ops(n).as_array().unwrap().clone();
        ops.push(json!({"op": "update", "id": e, "fields": {"name": format!("Renamed {n}")}}));
        ops.push(json!({"op": "delete", "id": note}));
        write(&mut r, "work", json!(ops));
        let (l, v) = land(&mut r, "work");
        landings.push(l);
        versions.push(v);
    }
    // four views on canon, each with its own change; v2 and v3 also change an entity the next
    // landing changes, so their merge onto it conflicts and they build from the store state;
    // one more proposal left open
    let views: Vec<String> = (0..4).map(|i| format!("v{i}")).collect();
    let contested = first.created["$e5"].clone();
    for (i, v) in views.iter().enumerate() {
        let mut ops = doc_ops(10 + i).as_array().unwrap().clone();
        if i >= 2 {
            ops.push(
                json!({"op": "update", "id": contested, "fields": {"name": format!("View {i}")}}),
            );
        }
        write(&mut r, v, json!(ops));
    }
    write(&mut r, "open", doc_ops(20));
    let (_, open) = propose(&mut r, "open");
    versions.push(open);
    // a landing after the views
    let mut ops = doc_ops(30).as_array().unwrap().clone();
    ops.push(json!({"op": "update", "id": contested, "fields": {"name": "Landed"}}));
    write(&mut r, "work", json!(ops));
    land(&mut r, "work");

    let st = r.read();
    st.graph(&Scope::Canon).unwrap();
    st.lexicon(&Scope::Canon).unwrap();
    for l in &landings[..4] {
        let scope = st.resolve_scope(l).unwrap();
        assert_matches_rebuild(&st, l, &scope);
        let (shared, len) = shared_with_canon(&st, &scope);
        assert!(shared > 0 && shared < len, "{l}: {shared} of {len} shared");
    }
    for v in &versions {
        let scope = st.resolve_scope(v).unwrap();
        assert_matches_rebuild(&st, v, &scope);
        let (shared, len) = shared_with_canon(&st, &scope);
        assert!(shared > 0, "{v}: {shared} of {len} shared");
    }
    for (i, v) in views.iter().enumerate() {
        let scope = Scope::View(v.clone());
        assert_eq!(
            st.conflicts(&scope).unwrap().is_empty(),
            i < 2,
            "{v}: conflicts"
        );
        assert_matches_rebuild(&st, v, &scope);
        let (shared, len) = shared_with_canon(&st, &scope);
        assert!(shared > 0, "{v}: {shared} of {len} shared");
    }
}

#[test]
fn a_closed_view_drops_its_build() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    write(&mut r, "work", doc_ops(0));
    land(&mut r, "work");
    write(&mut r, "side", doc_ops(1));
    let scope = Scope::View("side".into());
    r.read().lexicon(&scope).unwrap();
    assert!(r.read().lexicon_built(&scope));
    r.view_close(&writer(), &["side".to_string()], "").unwrap();
    assert!(
        !r.read().lexicon_built(&scope),
        "a closed view keeps no build"
    );
}

// r6901: what a state retains across landings, by owner. Two fixed-content workloads land 96
// times: one reuses a fixed set of view names, the other makes and closes a new view per
// landing. Both write new text versions of the same blocks (restated elsewhere, so drift reads
// their texts), keep canon and three review targets open, read old landings and proposal
// versions past their caches' caps, and close views. At each checkpoint the drift cache stays
// within its bounds, and the views, closed entries and plan heads are counted apart from it.

/// r6901: answers each open item of `view`'s change plan that readiness gates (a tension item
/// confirmed; an item on stable content by its first allowed act), as rdy-qa's intake does
/// before a propose.
fn answer_items(r: &mut Rdy, view: &str) {
    use rdy_engine::plan::api::{ItemState, PlanAnswerInput, PlanRow};
    use rdy_model::plan::{PlanAct, PlanKind};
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
                kind if i.stable => *rdy_engine::plan::allowed_acts(kind).first()?,
                _ => return None,
            };
            Some(PlanAnswerInput {
                item: i.id.clone(),
                act,
                reason: Some("test: checked".into()),
            })
        })
        .collect();
    for chunk in inputs.chunks(rdy_model::plan::MAX_PLAN_ANSWERS) {
        r.answer_plan(&writer(), view, chunk).unwrap();
    }
}

/// r6901: proposes `view` with its gating plan items answered; returns the version's scope text.
fn propose_answered(r: &mut Rdy, view: &str) -> String {
    answer_items(r, view);
    format!(
        "proposal:{}",
        r.propose(&writer(), view, "t", Some(SUMMARY)).unwrap().id
    )
}

/// r6901: proposes (answered) and lands `view`; returns the landing's scope text and the
/// version's.
fn land_answered(r: &mut Rdy, view: &str) -> (String, String) {
    let version = propose_answered(r, view);
    let id = version.trim_start_matches("proposal:").to_string();
    let landing = r.land(&approver(), &id).unwrap();
    (format!("landing:{landing}"), version)
}

/// The landings after which a workload counts what the state retains.
const CHECKPOINTS: [usize; 4] = [0, 5, 24, 96];

/// How many source blocks a landing rewrites, and how many review targets stay open.
const REWRITTEN: usize = 5;
const REVIEWS: usize = 3;

/// The sentence source `k` holds at version `n`: the same length at every version.
fn sentence(k: usize, n: usize) -> String {
    format!(
        "Every job of kind {k} retries for {:03} seconds and then reports a failure to the owner of queue {k}.",
        n % 1000
    )
}

/// The view names: reused (a fixed set), or a new one per landing, closed after it lands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Names {
    Reused,
    NewClosed,
}

/// A workload's project and what it made.
struct Workload {
    _dir: tempfile::TempDir,
    r: Rdy,
    sources: Vec<String>,
    landings: Vec<String>,
    versions: Vec<String>,
    names: Names,
}

impl Workload {
    /// The seed (sources, each restated by another block), landed, and the review targets:
    /// each edits one source in its own view and is proposed, and stays open.
    fn new(names: Names) -> Workload {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
        let n = REWRITTEN + REVIEWS;
        let mut ops = vec![
            json!({"op": "create", "type": "doc", "id": "$d", "fields": {"title": "Jobs", "doc_type": "page"}}),
            json!({"op": "create", "type": "doc", "id": "$o", "fields": {"title": "Ops", "doc_type": "page"}}),
        ];
        for k in 0..n {
            ops.push(json!({"op": "create", "type": "prose", "id": format!("$s{k}"), "parent": "$d", "body": sentence(k, 0)}));
            ops.push(json!({"op": "create", "type": "prose", "id": format!("$r{k}"), "parent": "$o", "body": format!("In short: {}", sentence(k, 0))}));
        }
        let w = write(&mut r, "seed", json!(ops));
        land_answered(&mut r, "seed");
        let sources: Vec<String> = (0..n)
            .map(|k| w.created[&format!("$s{k}")].clone())
            .collect();
        for i in 0..REVIEWS {
            let k = REWRITTEN + i;
            let view = format!("review-{i}");
            write(
                &mut r,
                &view,
                json!([{"op": "update", "id": sources[k], "body": sentence(k, 500 + i)}]),
            );
            propose_answered(&mut r, &view);
        }
        Workload {
            _dir: dir,
            r,
            sources,
            landings: vec![],
            versions: vec![],
            names,
        }
    }

    /// Landing `i`: the rewritten sources' new texts, written, read, proposed and landed in
    /// this workload's view; the view closed (a new name) or a side view closed (reused names);
    /// an old landing and an old proposal version read; the tensions read before and after.
    fn land_one(&mut self, i: usize) {
        let view = match self.names {
            Names::Reused => "work".to_string(),
            Names::NewClosed => format!("land-{i:04}"),
        };
        let ops: Vec<Value> = (0..REWRITTEN)
            .map(|k| json!({"op": "update", "id": self.sources[k], "body": sentence(k, i + 1)}))
            .collect();
        write(&mut self.r, &view, json!(ops));
        self.r.read().tensions().unwrap();
        let (landing, version) = land_answered(&mut self.r, &view);
        self.landings.push(landing);
        self.versions.push(version);
        self.r.read().tensions().unwrap();
        match self.names {
            Names::NewClosed => {
                if !self.r.read().view_head(&view).is_some_and(|h| h.closed) {
                    self.r.view_close(&writer(), &[view], "").unwrap();
                }
            }
            Names::Reused => {
                // a side view, written and closed, reopened by undoing its close next time
                if self.r.read().view_head("side").is_some_and(|h| h.closed) {
                    self.r.undo(&writer(), "side", None, false).unwrap();
                }
                let k = REWRITTEN + REVIEWS - 1;
                write(
                    &mut self.r,
                    "side",
                    json!([{"op": "update", "id": self.sources[k], "body": sentence(k, 700 + i)}]),
                );
                self.r.read().tensions().unwrap();
                self.r
                    .view_close(&writer(), &["side".to_string()], "")
                    .unwrap();
            }
        }
        // an old landing and an old proposal version, rotating past the caches' caps
        let back = 1 + (i * 7) % 24;
        if let Some(at) = self.landings.len().checked_sub(back) {
            let st = self.r.read();
            for s in [&self.landings[at], &self.versions[at]] {
                let scope = st.resolve_scope(s).unwrap();
                st.materialized(&scope).unwrap();
            }
        }
        let st = self.r.read();
        st.tensions().unwrap();
        for k in 0..REVIEWS {
            st.materialized(&Scope::View(format!("review-{k}")))
                .unwrap();
        }
    }

    /// What the state retains now, its tensions read.
    fn owners(&self) -> RetainedOwners {
        let st = self.r.read();
        st.tensions().unwrap();
        st.retained_owners_for_tests()
    }

    /// Lands up to the last checkpoint, counting at each.
    fn run(names: Names) -> (Workload, Vec<(usize, RetainedOwners)>) {
        let mut w = Workload::new(names);
        let mut out = vec![(0, w.owners())];
        for i in 1..=CHECKPOINTS[3] {
            w.land_one(i);
            if CHECKPOINTS.contains(&i) {
                out.push((i, w.owners()));
            }
        }
        for (at, o) in &out {
            eprintln!("{names:?} after {at} landings: {o:?}");
        }
        (w, out)
    }
}

/// The drift cache a checkpoint's state holds.
fn drift(o: &RetainedOwners) -> CacheStats {
    o.drift.expect("the tension set is built")
}

/// The checks both name workloads share: the drift cache within its default bounds, no closed
/// view holding a build, the memos within their caps.
fn bounded(names: Names, table: &[(usize, RetainedOwners)]) {
    for (at, o) in table {
        let d = drift(o);
        assert!(
            d.entries() <= DRIFT_CACHE_ENTRIES && d.bytes <= DRIFT_CACHE_BYTES,
            "{names:?} {at}: {d:?}"
        );
        assert!(d.peak_bytes <= DRIFT_CACHE_BYTES, "{names:?} {at}: {d:?}");
        assert_eq!(
            o.built_closed, 0,
            "{names:?} {at}: a closed view keeps no build"
        );
        assert!(o.memo_entries <= 4 * 8, "{names:?} {at}: {o:?}");
        assert!(
            o.as_of_entries <= 2 * rdy_engine::AS_OF_CACHE_ENTRIES,
            "{names:?} {at}: {o:?}"
        );
    }
}

/// r6901: views reused by name hold their refs fixed: after the first landings, the open and
/// closed views and the plan heads stay where they were while new text versions land. Their
/// metadata grows only with what a ref includes (the side view, written each landing and
/// closed, includes one change more each time): one change id a change, nothing else. The
/// drift cache stays within its bounds.
#[test]
fn r6901_reused_view_names_account_for_metadata() {
    let (_w, table) = Workload::run(Names::Reused);
    bounded(Names::Reused, &table);
    let at = |n: usize| &table.iter().find(|(a, _)| *a == n).unwrap().1;
    let base = at(5);
    for n in [24, 96] {
        let o = at(n);
        assert_eq!(
            (
                o.open_views,
                o.closed_views,
                o.plan_heads,
                o.plan_head_bytes
            ),
            (
                base.open_views,
                base.closed_views,
                base.plan_heads,
                base.plan_head_bytes
            ),
            "{n}: the refs are fixed"
        );
        assert_eq!(
            (o.open_touched, o.closed_touched),
            (base.open_touched, base.closed_touched),
            "{n}: touched memos"
        );
        let bytes = |o: &RetainedOwners| o.open_view_bytes + o.closed_view_bytes;
        let included = |o: &RetainedOwners| o.open_included + o.closed_included;
        assert_eq!(
            bytes(o) - bytes(base),
            (included(o) - included(base)) * std::mem::size_of::<Hash>(),
            "{n}: view metadata grows by one change id a change included"
        );
    }
}

/// r6901: a new view per landing, closed after it, adds one closed entry and one plan head per
/// landing, each of a fixed size (its name, its included list and its touched memo, no build);
/// that metadata is counted apart from the drift cache, which stays within its bounds.
#[test]
fn r6901_new_closed_views_account_for_metadata() {
    let (_w, table) = Workload::run(Names::NewClosed);
    bounded(Names::NewClosed, &table);
    let at = |n: usize| &table.iter().find(|(a, _)| *a == n).unwrap().1;
    let first = at(5);
    for n in [24, 96] {
        let o = at(n);
        let added = n - 5;
        assert_eq!(o.open_views, first.open_views, "{n}: open views are fixed");
        assert_eq!(
            o.closed_views - first.closed_views,
            added,
            "{n}: one closed ref a landing"
        );
        let per_ref = (o.closed_view_bytes - first.closed_view_bytes) / added;
        let plan_per_ref =
            (o.plan_head_bytes - first.plan_head_bytes) / (o.plan_heads - first.plan_heads).max(1);
        eprintln!(
            "{n}: {per_ref} closed-entry bytes and {plan_per_ref} plan-head bytes per added ref"
        );
        assert!(o.plan_heads - first.plan_heads <= added, "{n}: {o:?}");
        assert!(per_ref <= 1024, "{n}: {per_ref} bytes per closed ref");
        assert!(
            plan_per_ref <= 256,
            "{n}: {plan_per_ref} bytes per plan head"
        );
    }
    // the bytes per added ref are the same over both spans: the metadata grows with the refs
    let (a, b) = (at(24), at(96));
    let early = (a.closed_view_bytes - first.closed_view_bytes) / 19;
    let late = (b.closed_view_bytes - a.closed_view_bytes) / 72;
    assert!(
        early.abs_diff(late) <= 16,
        "{early} and {late} bytes per closed ref"
    );
}

/// r6901: across many landings the drift cache keeps only what its bounds allow: with a small
/// bound it holds at most that from the first checkpoint on, evicting what it read before; the
/// carried set holds one cache, and an old reader held across the evictions keeps its own
/// state, released when it is dropped.
#[test]
fn r6901_many_landings_keep_only_bounded_cache_history() {
    let caps = CacheCaps {
        entries: 32,
        bytes: 16 * 1024,
    };
    let before = drift_cache_caps_for_tests(Some(caps));
    let mut w = Workload::new(Names::NewClosed);
    let mut table = vec![(0, w.owners())];
    let mut old = None;
    let start = drift_cache_lifetimes_for_tests();
    for i in 1..=CHECKPOINTS[3] {
        w.land_one(i);
        if i == 5 {
            old = Some(w.r.read());
        }
        if CHECKPOINTS.contains(&i) {
            table.push((i, w.owners()));
        }
    }
    for (at, o) in &table {
        let d = drift(o);
        eprintln!("bounded after {at} landings: {d:?}");
        assert!(
            d.entries() <= caps.entries && d.bytes <= caps.bytes,
            "{at}: {d:?}"
        );
        assert!(d.peak_bytes <= caps.bytes, "{at}: {d:?}");
    }
    let last = drift(&table[3].1);
    assert!(last.evicted > 0, "the history passed the bound: {last:?}");
    // every temporary cache a landing made is gone; what stays is the carried set's cache and
    // the old reader's (when its set is not the carried one's)
    let mid = drift_cache_lifetimes_for_tests();
    let live = (mid.made - start.made) - (mid.dropped - start.dropped);
    assert!(
        live <= 1,
        "{live} caches made in the run still live: {mid:?}"
    );
    let old_cache = old.as_ref().and_then(|s| s.drift_cache_stats());
    drop(old);
    let end = drift_cache_lifetimes_for_tests();
    eprintln!("old reader's cache {old_cache:?}; lifetimes {start:?} {mid:?} {end:?}");
    assert_eq!(
        (end.made - mid.made, end.dropped >= mid.dropped),
        (0, true),
        "dropping the old reader makes no cache"
    );
    drift_cache_caps_for_tests(before);
}

/// r6901: a landing's canon part is carried with a cache of its own (canon's empty writes):
/// it holds the older texts the canon form reads while the carry runs, and is dropped when the
/// carry returns. The carried set's cache does not take it over: the landing leaves no cache
/// live beyond the one the carried set shares with the state before.
#[test]
fn r6901_temporary_canon_cache_is_released() {
    let mut w = Workload::new(Names::NewClosed);
    for i in 1..=3 {
        w.land_one(i);
    }
    let view = "land-temp";
    let ops: Vec<Value> = (0..REWRITTEN)
        .map(|k| json!({"op": "update", "id": w.sources[k], "body": sentence(k, 900)}))
        .collect();
    write(&mut w.r, view, json!(ops));
    w.r.read().tensions().unwrap();
    let version = propose_answered(&mut w.r, view);
    w.r.read().tensions().unwrap();
    let carried = w.r.read().drift_cache_stats().expect("built");
    let before = drift_cache_lifetimes_for_tests();
    w.r.land(&approver(), version.trim_start_matches("proposal:"))
        .unwrap();
    let st = w.r.read();
    st.tensions().unwrap();
    let after = drift_cache_lifetimes_for_tests();
    assert_eq!(
        st.tensions_carried(),
        Some(true),
        "the landing carried the set"
    );
    let made = after.made - before.made;
    assert!(
        made >= 1,
        "the canon carry made a cache of its own: {before:?} {after:?}"
    );
    assert_eq!(
        after.dropped - before.dropped,
        made,
        "each one is dropped: {before:?} {after:?}"
    );
    assert!(
        after.dropped_peak_bytes > 0,
        "the temporaries held texts while the carry ran: {after:?}"
    );
    let now = st.drift_cache_stats().expect("built");
    eprintln!("carried cache {carried:?} -> {now:?}; temporaries {before:?} -> {after:?}");
    assert!(now.entries() <= DRIFT_CACHE_ENTRIES && now.bytes <= DRIFT_CACHE_BYTES);
}

// r7002: a published state carries the coverage the state before memoised, so that the first
// read of a scope may carry it instead of building it in full. A label this state has worked
// out again holds no carried entry beside its current one, and a view with no change (emptied
// by its landing, closed, or with no ref) carries nothing into the next state. An active view
// nobody read keeps its carry until it is read.

/// r7002: a project with one landed doc.
fn r7002_project() -> (tempfile::TempDir, Rdy) {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    write(&mut r, "work", doc_ops(0));
    land(&mut r, "work");
    (dir, r)
}

/// The labels of the published state's coverage memo: those it worked out, and those it may
/// carry from.
fn memo_labels(r: &Rdy) -> (Vec<String>, Vec<String>) {
    r.read().coverage_labels_for_tests()
}

/// Whether the published state may carry from an entry of `label`.
fn carries(r: &Rdy, label: &str) -> bool {
    memo_labels(r).1.iter().any(|l| l == label)
}

/// The one memo entry of `label` the published state holds.
fn only_entry(r: &Rdy, label: &str) -> std::sync::Weak<dyn std::any::Any + Send + Sync> {
    let mut held = r.read().coverage_entries_for_tests(label);
    assert_eq!(held.len(), 1, "{label}: one entry");
    held.remove(0)
}

/// r7002: once canon's coverage is read again after a landing changed it, the state holds no
/// carried canon entry beside its current one, and nothing holds the old entry. A carry that
/// keeps the entry before whole (nothing it read changed) keeps it through one memo edge.
#[test]
fn r7002_ready_coverage_has_no_previous_edge() {
    let (_d, mut r) = r7002_project();
    let first = r.read().coverage_issues(&Scope::Canon).unwrap();
    // a changed five-block doc lands
    r.new_doc(&writer(), "five", "five", None, Some("Five"))
        .unwrap();
    land(&mut r, "five");
    let carried = only_entry(&r, "canon");
    assert!(carries(&r, "canon"), "{:?}", memo_labels(&r));
    // every old reader dropped
    drop(first);
    let again = r.read().coverage_issues(&Scope::Canon).unwrap();
    let (current, previous) = memo_labels(&r);
    let both: Vec<&String> = previous.iter().filter(|l| current.contains(l)).collect();
    assert!(both.is_empty(), "superseded carry: {both:?}");
    assert_eq!(
        r.read().coverage_entries_for_tests("canon").len(),
        1,
        "one entry"
    );
    assert!(
        carried.upgrade().is_none(),
        "the changed label's old entry has no owner"
    );
    assert_eq!(
        *again,
        issues_rebuilt_for_tests(&r.read(), &Scope::Canon).unwrap()
    );

    // a write in a view leaves canon as it was: its entry is carried whole
    let kept = only_entry(&r, "canon");
    write(&mut r, "side", doc_ops(1));
    let builds = rdy_engine::coverage::state_layer_builds();
    let same = r.read().coverage_issues(&Scope::Canon).unwrap();
    assert_eq!(rdy_engine::coverage::state_layer_builds(), builds);
    assert!(Arc::ptr_eq(&same, &again), "the entry before, whole");
    assert!(!carries(&r, "canon"), "{:?}", memo_labels(&r));
    let held = only_entry(&r, "canon");
    assert!(held.ptr_eq(&kept), "the same entry");
    drop((same, again));
    assert_eq!(kept.strong_count(), 1, "one memo edge owns it");
}

/// r7002: a view whose coverage was read and that then has no change carries none of it into
/// the next state: emptied by its landing, closed by hand, or with no ref at all. A state read
/// before keeps its own result until it is dropped.
#[test]
fn r7002_empty_closed_and_absent_views_leave_no_carried_inputs() {
    // emptied by its landing
    let (_d, mut r) = r7002_project();
    write(&mut r, "side", doc_ops(1));
    let side = Scope::View("side".into());
    let held = r.read();
    let read = held.coverage_issues(&side).unwrap();
    let entry = only_entry(&r, "view/side");
    land(&mut r, "side");
    assert!(
        r.read().included("side").is_empty(),
        "the landing empties it"
    );
    assert!(r.read().has_view("side"));
    write(&mut r, "other", doc_ops(2));
    assert!(!carries(&r, "view/side"), "{:?}", memo_labels(&r));
    assert!(Arc::ptr_eq(&held.coverage_issues(&side).unwrap(), &read));
    assert!(entry.upgrade().is_some(), "the held state keeps its own");
    drop((held, read));
    assert!(entry.upgrade().is_none(), "nothing else holds it");
    // read again, it is worked out for the empty view
    assert_eq!(
        *r.read().coverage_issues(&side).unwrap(),
        issues_rebuilt_for_tests(&r.read(), &side).unwrap()
    );

    // closed by hand
    let (_d, mut r) = r7002_project();
    write(&mut r, "shut", doc_ops(1));
    let shut = Scope::View("shut".into());
    r.read().coverage_issues(&shut).unwrap();
    let entry = only_entry(&r, "view/shut");
    r.view_close(&writer(), &["shut".to_string()], "").unwrap();
    assert!(r.read().view_head("shut").is_some_and(|h| h.closed));
    assert!(!carries(&r, "view/shut"), "{:?}", memo_labels(&r));
    write(&mut r, "other", doc_ops(2));
    assert!(!carries(&r, "view/shut"), "{:?}", memo_labels(&r));
    assert!(entry.upgrade().is_none(), "nothing holds it");
    assert_eq!(r.read().view_names(), vec!["other", "shut", "work"]);

    // no ref: the view reads canon
    let (_d, mut r) = r7002_project();
    let ghost = Scope::View("ghost".into());
    r.read().coverage_issues(&ghost).unwrap();
    let entry = only_entry(&r, "view/ghost");
    write(&mut r, "other", doc_ops(2));
    assert!(!r.read().has_view("ghost"));
    assert!(!carries(&r, "view/ghost"), "{:?}", memo_labels(&r));
    assert!(entry.upgrade().is_none(), "nothing holds it");
}

/// r7002: an active view whose coverage nobody reads keeps its carry through publishes that do
/// not touch it (a write and a propose in another view); its next read carries it, equals a
/// full build, and leaves no carried entry beside the current one.
#[test]
fn r7002_active_unread_carry_survives_intermediate_publishes() {
    let (_d, mut r) = r7002_project();
    write(&mut r, "active", doc_ops(1));
    let active = Scope::View("active".into());
    r.read().coverage_issues(&active).unwrap();
    write(&mut r, "other", doc_ops(2));
    assert!(carries(&r, "view/active"), "{:?}", memo_labels(&r));
    propose(&mut r, "other");
    assert!(carries(&r, "view/active"), "{:?}", memo_labels(&r));
    let builds = rdy_engine::coverage::state_layer_builds();
    let got = r.read().coverage_issues(&active).unwrap();
    assert_eq!(
        rdy_engine::coverage::state_layer_builds(),
        builds,
        "carried, not built in full"
    );
    assert_eq!(*got, issues_rebuilt_for_tests(&r.read(), &active).unwrap());
    let (current, previous) = memo_labels(&r);
    assert!(current.iter().any(|l| l == "view/active"), "{current:?}");
    assert!(!previous.iter().any(|l| l == "view/active"), "{previous:?}");
    assert_eq!(r.read().coverage_entries_for_tests("view/active").len(), 1);
}
