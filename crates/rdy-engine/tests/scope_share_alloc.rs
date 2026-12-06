//! A scope off canon holds only what differs from canon. Reading an old landing, a proposal
//! version or a view after a landing, with its graph and lexicon, adds a small part of what
//! canon's own build holds, not a private copy of the whole project. The vector weights a
//! briefing and a search fill count too (D-AT49D). Its own binary: the global allocator below
//! counts the live bytes of the whole process, and no other test shares it.
use rdy_engine::testkit::rebuilt_scope_for_tests;
use rdy_engine::vectors::{Doc, WeightScope};
use rdy_engine::*;
use rdy_model::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// A global allocator that keeps the live bytes of the process.
mod live_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicIsize, Ordering};

    pub struct Live;

    static LIVE: AtomicIsize = AtomicIsize::new(0);

    thread_local! {
        /// The live bytes this thread allocated and freed (its own count: another thread's
        /// allocations never move it). A const cell with no destructor: reading it allocates
        /// nothing, so the allocator may use it.
        static MINE: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    }

    /// Adds `n` to this thread's count (nothing while the thread ends).
    fn mine(n: isize) {
        let _ = MINE.try_with(|c| c.set(c.get() + n));
    }

    // SAFETY: every call goes to `System` with the caller's arguments unchanged.
    #[allow(unsafe_code)]
    unsafe impl GlobalAlloc for Live {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
            mine(layout.size() as isize);
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
            mine(layout.size() as isize);
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc_zeroed` requires.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
            mine(-(layout.size() as isize));
            // SAFETY: `ptr` came from `System` with `layout` (every allocation here is System's).
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            LIVE.fetch_add(
                new_size as isize - layout.size() as isize,
                Ordering::Relaxed,
            );
            mine(new_size as isize - layout.size() as isize);
            // SAFETY: `ptr` came from `System` with `layout`; the caller's new size.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    /// The bytes `f` left live: what it allocated and did not free.
    pub fn kept_by(f: impl FnOnce()) -> isize {
        let start = LIVE.load(Ordering::SeqCst);
        f();
        LIVE.load(Ordering::SeqCst) - start
    }

    /// The process's live bytes so far (a test reads the difference between two reads).
    pub fn now() -> isize {
        LIVE.load(Ordering::SeqCst)
    }

    /// This thread's live bytes so far (a test reads the difference between two reads).
    pub fn here() -> isize {
        MINE.with(std::cell::Cell::get)
    }

    /// The bytes `f` left live on this thread: what it allocated and did not free, whatever
    /// another thread does meanwhile.
    pub fn kept_here_by(f: impl FnOnce()) -> isize {
        let start = MINE.with(std::cell::Cell::get);
        f();
        MINE.with(std::cell::Cell::get) - start
    }
}

#[global_allocator]
static ALLOC: live_alloc::Live = live_alloc::Live;

/// The tests of this binary run one at a time: each reads the live bytes of the whole process.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Takes this binary's one-at-a-time lock (a test that failed holding it does not stop the rest).
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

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

/// Proposes and lands view `view`; returns the landing's scope text and the version's.
fn land(r: &mut Rdy, view: &str) -> (String, String) {
    let p = r.propose(&writer(), view, "t", Some(SUMMARY)).unwrap();
    let landing = r.land(&approver(), &p.id).unwrap();
    (format!("landing:{landing}"), format!("proposal:{}", p.id))
}

/// A doc of `n` entities and `n` notes that name them, in one write.
fn doc_ops(doc: usize, n: usize) -> Value {
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$d", "fields": {"title": format!("Guide {doc}"), "doc_type": "page"}}),
        json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}}),
    ];
    for i in 0..n {
        ops.push(
            json!({"op": "create", "type": "entity", "id": format!("$e{i}"), "parent": "$s",
            "fields": {"name": format!("Widget {doc} {i}")}}),
        );
        ops.push(json!({"op": "create", "type": "note", "id": format!("$n{i}"), "parent": "$s",
            "body": format!("The Widget {doc} {i} feeds the Gateway `code_{doc}_{i}` and the Ledger of part {i}.")}));
    }
    json!(ops)
}

/// The live bytes reading `scope` with its graph and lexicon adds to `st`.
fn read_cost(st: &ReadState, scope: &Scope) -> isize {
    live_alloc::kept_by(|| {
        st.materialized(scope).unwrap();
        st.graph(scope).unwrap();
        st.lexicon(scope).unwrap();
    })
}

/// The live bytes filling `scope`'s vector weights adds to `st`, the way a briefing and a search
/// read them. The briefing reads the blocks whose body starts with `source` (one doc's notes):
/// each one's two vectors, and the norms of every block that shares a seed word or a seed
/// target with it (every seed, a superset of the 64 heaviest a briefing takes). The search
/// ranks every block that holds a word of `query`, which reads each one's lexical norm.
fn weight_cost(st: &ReadState, scope: &Scope, source: &str, query: &[&str]) -> isize {
    let m = st.materialized(scope).unwrap();
    let lexicon = st.lexicon(scope).unwrap();
    let sources: Vec<BlockId> = m
        .iter()
        .filter(|b| b.body.starts_with(source))
        .map(|b| b.id.clone())
        .collect();
    assert!(!sources.is_empty(), "{source}: the briefing has sources");
    live_alloc::kept_by(|| {
        let w = st.vector_weights(WeightScope::Read(scope)).unwrap();
        let mut norms = 0;
        for id in &sources {
            let d = Doc::Block(id);
            w.lexical(d).unwrap();
            w.link(d).unwrap();
            let words: Option<Vec<String>> = w
                .counts(d)
                .map(|c| c.iter().map(|(k, _)| k.to_string()).collect());
            for word in words.unwrap_or_default() {
                if w.word_is_seed(&word) {
                    for cand in lexicon.word_blocks_of(&word).into_iter().flatten() {
                        w.lexical_norm(Doc::Block(cand)).unwrap();
                        norms += 1;
                    }
                }
            }
            for t in w
                .targets(d)
                .map(|t| t.iter().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
            {
                if w.target_is_seed(&t) {
                    for cand in lexicon.pointing_at(&t).into_iter().flatten() {
                        w.link_norm(Doc::Block(cand)).unwrap();
                        norms += 1;
                    }
                }
            }
        }
        for word in query {
            for hit in lexicon.word_blocks_of(word).into_iter().flatten() {
                w.lexical_norm(Doc::Block(hit)).unwrap();
                norms += 1;
            }
        }
        assert!(
            norms > 1000,
            "the reads fill the weights: {norms} norm reads"
        );
    })
}

#[test]
fn scopes_off_canon_add_under_a_tenth_of_canon() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    // about 4000 blocks, landed
    let mut entities = vec![];
    for doc in 0..20 {
        let w = write(&mut r, "work", doc_ops(doc, 100));
        entities.push(w.created["$e0"].clone());
        entities.push(w.created["$e1"].clone());
    }
    land(&mut r, "work");
    // four landings that each change a few blocks; their landings are read below
    let mut landings = vec![];
    let mut versions = vec![];
    for (n, e) in entities.iter().take(4).enumerate() {
        let mut ops = doc_ops(100 + n, 2).as_array().unwrap().clone();
        ops.push(json!({"op": "update", "id": e, "fields": {"name": format!("Renamed {n}")}}));
        write(&mut r, "work", json!(ops));
        let (l, v) = land(&mut r, "work");
        landings.push(l);
        versions.push(v);
    }
    // four views, two of which conflict with the landing after them
    let contested = entities[10].clone();
    let views: Vec<String> = (0..4).map(|i| format!("v{i}")).collect();
    for (i, v) in views.iter().enumerate() {
        let mut ops = doc_ops(200 + i, 2).as_array().unwrap().clone();
        if i >= 2 {
            ops.push(
                json!({"op": "update", "id": contested, "fields": {"name": format!("View {i}")}}),
            );
        }
        write(&mut r, v, json!(ops));
    }
    let mut ops = doc_ops(300, 2).as_array().unwrap().clone();
    ops.push(json!({"op": "update", "id": contested, "fields": {"name": "Landed"}}));
    write(&mut r, "work", json!(ops));
    land(&mut r, "work");

    let st = r.read();
    // canon's build with its graph and lexicon, and what a build of it from the store holds
    st.graph(&Scope::Canon).unwrap();
    st.lexicon(&Scope::Canon).unwrap();
    let mut held = None;
    let canon = live_alloc::kept_by(|| {
        held = Some(rebuilt_scope_for_tests(&st, &Scope::Canon).unwrap());
    });
    drop(held);
    assert!(canon > 1_000_000, "canon holds {canon} bytes");
    let mut scopes: Vec<(String, Scope)> = vec![];
    for s in landings.iter().chain(&versions) {
        scopes.push((s.clone(), st.resolve_scope(s).unwrap()));
    }
    for v in &views {
        scopes.push((v.clone(), Scope::View(v.clone())));
    }
    let mut costs: BTreeMap<String, isize> = BTreeMap::new();
    for (what, scope) in &scopes {
        let added = read_cost(&st, scope);
        eprintln!("{what}: {added} bytes (canon {canon})");
        assert!(
            added * 10 < canon,
            "{what} added {added} bytes: canon holds {canon}"
        );
        costs.insert(what.clone(), added);
    }
    // D-AT49D: on an old landing and on views read after a landing (one that merges cleanly,
    // one that conflicts), a briefing and a search fill the weights. All the scope holds beyond
    // canon's build, its blocks, graph, lexicon and weights, stays under a tenth of canon's.
    let weighed = [
        (landings[0].clone(), "The Widget 100 "),
        ("v0".to_string(), "The Widget 200 "),
        ("v2".to_string(), "The Widget 202 "),
    ];
    for (what, source) in weighed {
        let scope = &scopes.iter().find(|(w, _)| *w == what).unwrap().1;
        let weights = weight_cost(&st, scope, source, &["gateway", "ledger"]);
        let added = costs[&what] + weights;
        eprintln!("{what}: {weights} weight bytes, {added} in all (canon {canon})");
        assert!(weights > 0, "{what}: the reads cached weights");
        assert!(
            added * 10 < canon,
            "{what} added {added} bytes with its weights: canon holds {canon}"
        );
    }
}

/// r6901: the drift cache's accounted bytes cover what it allocates (its cell, both tables at
/// capacity, every kept value at capacity), with bounds that keep everything and with bounds
/// that evict; dropping the cache releases all of it. Counted on this test's thread alone, so
/// the harness's other threads add nothing.
#[test]
fn r6901_drift_cache_accounts_its_allocation() {
    use rdy_engine::tensions::drift::{CacheCaps, TextCache};
    let _serial = serial();
    let body = |i: usize| {
        (0..(9 + i % 30))
            .map(|w| format!("w{i}x{w}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let version = |i: usize| Hash::of(format!("version {i}").as_bytes());
    for caps in [
        CacheCaps::DEFAULT,
        CacheCaps {
            entries: 256,
            bytes: 64 * 1024,
        },
    ] {
        let mut cache = None;
        let mut stats = None;
        let kept = live_alloc::kept_here_by(|| {
            let c = TextCache::with_caps_for_tests(caps);
            for i in 0..3_000 {
                c.put_body_for_tests(version(i), &body(i));
                if i % 3 == 0 {
                    let words = (0..(1 + i % 7))
                        .map(|w| format!("removed{i}word{w}"))
                        .collect();
                    c.put_removed_for_tests(version(i), version(i + 1), words);
                }
            }
            stats = Some(c.stats());
            cache = Some(c);
        });
        let s = stats.unwrap();
        eprintln!("{caps:?}: {kept} bytes allocated, {s:?}");
        assert!(
            kept > 0 && kept as usize <= s.bytes,
            "{kept} allocated: {s:?}"
        );
        assert!(
            s.bytes <= s.caps.bytes && s.entries() <= s.caps.entries,
            "{s:?}"
        );
        let freed = live_alloc::kept_here_by(|| drop(cache.take()));
        assert!(
            -freed >= kept,
            "dropping the cache released {} of {kept} bytes",
            -freed
        );
    }
}

/// r6901: the drift cache's accounted bytes cover what it holds allocated after every
/// insertion and every eviction, never only at the end: texts and removed words inserted
/// alternately, with runs of larger values, so evictions free entries of both maps over and
/// over. A table that keeps its allocation while its reported capacity falls (a removal in
/// place leaves tombstones) would show here as live bytes above the accounted ones, and above
/// the bound. Counted on this test's thread alone, at the default bounds and at a small one.
#[test]
fn r6901_drift_cache_churn_stays_within_its_allocation() {
    use rdy_engine::tensions::drift::{CacheCaps, TextCache};
    let _serial = serial();
    let version = |i: usize| Hash::of(format!("churn {i}").as_bytes());
    // deterministic sizes: mostly small, with runs of larger values
    let words = |i: usize| {
        let big = (i / 500) % 4 == 3;
        let n = if big {
            200 + (i * 37) % 600
        } else {
            9 + (i * 13) % 40
        };
        (0..n).map(|w| format!("c{i}w{w}")).collect::<Vec<_>>()
    };
    for (caps, inserts) in [
        (CacheCaps::DEFAULT, 20_000),
        (
            CacheCaps {
                entries: 4_096,
                bytes: 64 * 1024,
            },
            20_000,
        ),
        (
            CacheCaps {
                entries: 64,
                bytes: 1 << 20,
            },
            5_000,
        ),
    ] {
        let start = live_alloc::here();
        let cache = TextCache::with_caps_for_tests(caps);
        let mut worst = (0isize, 0usize);
        let mut last = None;
        for i in 0..inserts {
            if i % 2 == 0 {
                let body = words(i).join(" ");
                drop(cache.put_body_for_tests(version(i), &body));
            } else {
                let w: Vec<String> = words(i).into_iter().take(1 + i % 23).collect();
                drop(cache.put_removed_for_tests(version(i), version(i + 1), w));
            }
            let live = live_alloc::here() - start;
            let s = cache.stats();
            assert!(
                live >= 0 && live as usize <= s.bytes,
                "{caps:?}, insertion {i}: {live} bytes live against {} accounted: {s:?}",
                s.bytes
            );
            assert!(
                s.bytes <= caps.bytes && s.entries() <= caps.entries,
                "{caps:?}, insertion {i}: {s:?}"
            );
            if s.bytes as isize - live > worst.0 {
                worst = (s.bytes as isize - live, i);
            }
            last = Some((live, s));
        }
        let (live, s) = last.unwrap();
        drop(cache);
        // (read before anything prints: the first print on a thread allocates its own state)
        let left = live_alloc::here() - start;
        eprintln!(
            "{caps:?}: {live} bytes live against {} accounted at the end, the widest margin {} at insertion {}; {left} left after the drop: {s:?}",
            s.bytes, worst.0, worst.1
        );
        assert!(s.evicted > 0, "{caps:?}: the churn evicted: {s:?}");
        assert_eq!(left, 0, "{caps:?}: dropping the cache releases all of it");
    }
}

/// r6901: the metadata model's collection bounds hold against the allocator at the sizes the
/// workloads reach and past them: the views map (imbl's hash trie, entries of a name and an
/// `Arc`), the plan heads (imbl's B+tree of a name and a hash, inserted in order and out of
/// order) and a touched memo (std's B-tree of block ids, collected and inserted). Each map is
/// built the way the states build theirs (a persistent insert into a clone, the old map
/// dropped); its allocation, less what the bound leaves to the caller (the values' own
/// allocations), stays within the bound.
#[test]
fn r6901_metadata_model_bounds_real_allocation() {
    use rdy_engine::tensions::set::{alloc_model, plan_heads_bytes};
    use std::mem::size_of;
    use std::sync::Arc;
    let _serial = serial();
    // a fixed shuffle, so the out-of-order inserts are the same every run
    let shuffled = |n: usize| {
        let mut v: Vec<usize> = (0..n).collect();
        let mut seed: u64 = 0x6901;
        for i in (1..n).rev() {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            v.swap(i, (seed >> 33) as usize % (i + 1));
        }
        v
    };
    for n in [
        1usize, 2, 4, 9, 16, 17, 28, 33, 64, 100, 128, 200, 400, 1000,
    ] {
        let names: Vec<String> = (0..n).map(|i| format!("land-{i:04}")).collect();
        let heap: usize = names.iter().map(String::capacity).sum();
        // the views map: the values' own allocations (an Arc each) are the caller's
        let mut views = None;
        let kept = live_alloc::kept_here_by(|| {
            let mut m: imbl::HashMap<String, Arc<u64>> = imbl::HashMap::new();
            for k in &names {
                let mut next = m.clone();
                next.insert(k.clone(), Arc::new(0));
                m = next;
            }
            views = Some(m);
        });
        let nodes = kept as usize - heap - n * (2 * size_of::<usize>() + size_of::<u64>());
        let bound = alloc_model::hash_map(n, size_of::<(String, Arc<u64>)>());
        eprintln!("views map of {n}: {nodes} bytes of nodes, bound {bound}");
        assert!(nodes <= bound, "views map of {n}: {nodes} > {bound}");
        drop(views);
        // the plan heads, in order and out of order (the bound counts the keys)
        for order in [(0..n).collect::<Vec<_>>(), shuffled(n)] {
            let mut heads = None;
            let kept = live_alloc::kept_here_by(|| {
                let mut m: imbl::OrdMap<String, Hash> = imbl::OrdMap::new();
                for &i in &order {
                    let mut next = m.clone();
                    next.insert(names[i].clone(), Hash::of(names[i].as_bytes()));
                    m = next;
                }
                heads = Some(m);
            });
            let m = heads.take().unwrap();
            let bound = plan_heads_bytes(&m);
            eprintln!("plan heads of {n}: {kept} bytes, bound {bound}");
            assert!(
                kept as usize <= bound,
                "plan heads of {n}: {kept} > {bound}"
            );
        }
        // a touched memo, collected and inserted out of order
        let ids: Vec<BlockId> = (0..n)
            .map(|i| BlockId::parse(&format!("p-{:05X}", i + 0x10000)).unwrap())
            .collect();
        let id_heap: usize = ids.iter().map(|b| b.as_str().len()).sum();
        let bound = alloc_model::btree_map(n, size_of::<BlockId>(), 0) + id_heap;
        let mut set = None;
        let collected = live_alloc::kept_here_by(|| {
            set = Some(
                ids.iter()
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>(),
            );
        });
        drop(set);
        let mut set = None;
        let inserted = live_alloc::kept_here_by(|| {
            let mut s = std::collections::BTreeSet::new();
            for i in shuffled(n) {
                s.insert(ids[i].clone());
            }
            set = Some(s);
        });
        drop(set);
        eprintln!("touched memo of {n}: {collected} / {inserted} bytes, bound {bound}");
        assert!(collected as usize <= bound && inserted as usize <= bound);
    }
}

// r6901: the same-workload census. The workloads are those of `tests/core/scope_share.rs`
// (fixed content: reused names, and a new view closed per landing), and a third that adds
// real content each landing. At each checkpoint the census reads the bytes the project's
// handle retains in the process, and the bytes a fresh open of a copy of the project retains
// after the same reads: what history leaves behind beyond what the project's current state
// needs is the difference, less each side's drift cache. At the last checkpoint each cache a
// state holds is emptied in turn, and the bytes that frees are that cache's alone.

/// Answers each open item of `view`'s change plan that readiness gates.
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

/// Proposes `view` with its gating items answered; returns the version's scope text.
fn propose_answered(r: &mut Rdy, view: &str) -> String {
    answer_items(r, view);
    format!(
        "proposal:{}",
        r.propose(&writer(), view, "t", Some(SUMMARY)).unwrap().id
    )
}

/// The census's checkpoints and the workloads' shape.
const CENSUS_AT: [usize; 4] = [0, 5, 24, 96];
const REWRITTEN: usize = 5;
const REVIEWS: usize = 3;

fn sentence(k: usize, n: usize) -> String {
    format!(
        "Every job of kind {k} retries for {:03} seconds and then reports a failure to the owner of queue {k}.",
        n % 1000
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// Fixed content, one reused view name and a side view closed and reopened.
    Reused,
    /// Fixed content, a new view per landing, closed after it lands.
    NewClosed,
    /// A new view per landing that also creates a new doc of three blocks.
    Content,
}

struct Census {
    _dir: tempfile::TempDir,
    r: Rdy,
    sources: Vec<String>,
    landings: Vec<String>,
    versions: Vec<String>,
    kind: Kind,
}

impl Census {
    fn new(kind: Kind) -> Census {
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
        let p = propose_answered(&mut r, "seed");
        r.land(&approver(), p.trim_start_matches("proposal:"))
            .unwrap();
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
        Census {
            _dir: dir,
            r,
            sources,
            landings: vec![],
            versions: vec![],
            kind,
        }
    }

    /// Landing `i`, as the core workloads land, with real content added for [`Kind::Content`].
    fn land_one(&mut self, i: usize) {
        let view = match self.kind {
            Kind::Reused => "work".to_string(),
            Kind::NewClosed | Kind::Content => format!("land-{i:04}"),
        };
        let mut ops: Vec<Value> = (0..REWRITTEN)
            .map(|k| json!({"op": "update", "id": self.sources[k], "body": sentence(k, i + 1)}))
            .collect();
        if self.kind == Kind::Content {
            ops.push(json!({"op": "create", "type": "doc", "id": "$n", "fields": {"title": format!("Note {i}"), "doc_type": "page"}}));
            for b in 0..3 {
                ops.push(json!({"op": "create", "type": "prose", "id": format!("$b{b}"), "parent": "$n",
                    "body": format!("Landing {i} adds part {b}: the batch window {i}{b} closes after {} minutes of quiet on line {b}.", 10 + i)}));
            }
        }
        write(&mut self.r, &view, json!(ops));
        self.r.read().tensions().unwrap();
        let version = propose_answered(&mut self.r, &view);
        let landing = self
            .r
            .land(&approver(), version.trim_start_matches("proposal:"))
            .unwrap();
        self.landings.push(format!("landing:{landing}"));
        self.versions.push(version);
        self.r.read().tensions().unwrap();
        match self.kind {
            Kind::NewClosed | Kind::Content => {
                if !self.r.read().view_head(&view).is_some_and(|h| h.closed) {
                    self.r.view_close(&writer(), &[view], "").unwrap();
                }
            }
            Kind::Reused => {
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
        reads(&self.r, Some((&self.landings, &self.versions, i)));
    }

    /// The bytes this test itself holds beside the project's handle.
    fn own_bytes(&self) -> usize {
        let strings = |v: &Vec<String>| {
            v.capacity() * std::mem::size_of::<String>()
                + v.iter().map(String::capacity).sum::<usize>()
        };
        strings(&self.sources) + strings(&self.landings) + strings(&self.versions)
    }
}

/// The reads every checkpoint makes: an old landing and an old proposal version (rotating past
/// the caches' caps, when given), the tensions and the review views.
fn reads(r: &Rdy, old: Option<(&Vec<String>, &Vec<String>, usize)>) {
    let st = r.read();
    if let Some((landings, versions, i)) = old {
        let back = 1 + (i * 7) % 24;
        if let Some(at) = landings.len().checked_sub(back) {
            for s in [&landings[at], &versions[at]] {
                let scope = st.resolve_scope(s).unwrap();
                st.materialized(&scope).unwrap();
            }
        }
    }
    st.tensions().unwrap();
    for k in 0..REVIEWS {
        st.materialized(&Scope::View(format!("review-{k}")))
            .unwrap();
    }
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &dest);
        } else if e.file_type().unwrap().is_file() {
            std::fs::copy(e.path(), dest).unwrap();
        }
    }
}

/// One checkpoint of the census.
#[derive(Debug, Clone)]
struct Row {
    at: usize,
    /// The bytes the project's handle retains (its states, caches and store).
    held: isize,
    /// The same for a fresh open of a copy of the project, after the same reads.
    fresh: isize,
    drift: usize,
    fresh_drift: usize,
    /// The metadata model's bytes (views, closed entries, plan heads) and the copy of that
    /// metadata, measured.
    model: usize,
    copied: isize,
    owners: rdy_engine::tensions::set::RetainedOwners,
}

impl Row {
    /// What history leaves retained beyond a fresh open's, less both drift caches.
    fn excess(&self) -> isize {
        (self.held - self.drift as isize) - (self.fresh - self.fresh_drift as isize)
    }
}

/// The bytes a fresh open of a copy of `c`'s project retains after the checkpoint's reads (no
/// old scope), and its drift cache's accounted bytes; with `reindexed`, the copy is reindexed
/// first, as the census's handle was, so both hold an index database just rebuilt.
fn fresh_open(c: &Census, reindexed: bool) -> (isize, usize) {
    let copy = tempfile::tempdir().unwrap();
    copy_tree(c.r.root(), copy.path());
    let start = live_alloc::now();
    let mut r = Rdy::open(copy.path()).unwrap();
    if reindexed {
        r.reindex().unwrap();
    }
    reads(&r, None);
    let held = live_alloc::now() - start;
    let drift = r.read().drift_cache_stats().map_or(0, |s| s.bytes);
    r.close().unwrap();
    (held, drift)
}

/// What emptying each owner frees at a checkpoint: each cache a state holds, then the
/// index's page cache (the store's index database, replaced by a reindex), then the old reader
/// (when held). The excess after the caches and the index cache are released is what remains
/// for the other owners.
#[derive(Debug, Clone)]
struct Released {
    at: usize,
    freed: Vec<(String, isize)>,
    /// The excess with the caches and the index cache released (an old reader still held).
    excess: isize,
    /// The bytes an old reader held from landing 5 frees when it drops, and the excess after.
    reader: Option<(isize, isize)>,
}

/// The census of workload `kind` to landing 96: a row at each checkpoint, and at 24 and 96,
/// after the row, every owner released ([`Released`]). With `reader`, a state read at landing
/// 5 is held until the last release.
fn census(kind: Kind, reader: bool) -> (Vec<Row>, Vec<Released>) {
    use rdy_engine::tensions::set::CacheOwner;
    let start = live_alloc::now();
    let mut c = Census::new(kind);
    reads(&c.r, None);
    let mut rows = vec![];
    let mut released = vec![];
    let mut old = None;
    let row = |c: &Census, at: usize| -> Row {
        let held = live_alloc::now() - start - c.own_bytes() as isize;
        let owners = c.r.read().retained_owners_for_tests();
        let drift = owners.drift.map_or(0, |d| d.bytes);
        let (fresh, fresh_drift) = fresh_open(c, false);
        let st = c.r.read();
        let mut copy = None;
        let copied = live_alloc::kept_by(|| copy = Some(st.metadata_copy_for_tests()));
        drop(copy);
        Row {
            at,
            held,
            fresh,
            drift,
            fresh_drift,
            model: owners.metadata_bytes(),
            copied,
            owners,
        }
    };
    for i in 0..=CENSUS_AT[3] {
        if i > 0 {
            c.land_one(i);
        }
        if i == 5 && reader {
            old = Some(c.r.read());
        }
        if !CENSUS_AT.contains(&i) {
            continue;
        }
        rows.push(row(&c, i));
        if i < 24 {
            continue;
        }
        let mut freed = vec![];
        let st = c.r.read();
        for owner in [
            CacheOwner::AsOf,
            CacheOwner::Memo,
            CacheOwner::Drift,
            CacheOwner::Vpos,
            CacheOwner::ProposalTouched,
            CacheOwner::Coverage,
        ] {
            let before = live_alloc::now();
            st.release_cache_for_tests(owner);
            freed.push((format!("{owner:?}"), before - live_alloc::now()));
        }
        drop(st);
        // the index's page cache: a reindex replaces the index database, then the same reads
        let before = live_alloc::now();
        c.r.reindex().unwrap();
        reads(&c.r, None);
        let st = c.r.read();
        st.release_cache_for_tests(CacheOwner::AsOf);
        st.release_cache_for_tests(CacheOwner::Drift);
        drop(st);
        freed.push(("index cache".to_string(), before - live_alloc::now()));
        // (a fresh open of a copy, reindexed too: both hold an index database just rebuilt)
        let fresh = fresh_open(&c, true);
        let excess = |c: &Census| {
            let held = live_alloc::now() - start - c.own_bytes() as isize;
            let drift = c.r.read().drift_cache_stats().map_or(0, |d| d.bytes) as isize;
            (held - drift) - (fresh.0 - fresh.1 as isize)
        };
        let after = excess(&c);
        let dropped = (i == CENSUS_AT[3]).then(|| old.take()).flatten().map(|o| {
            let before = live_alloc::now();
            drop(o);
            (before - live_alloc::now(), excess(&c))
        });
        released.push(Released {
            at: i,
            freed,
            excess: after,
            reader: dropped,
        });
    }
    let rest = live_alloc::now() - start - c.own_bytes() as isize;
    let before = live_alloc::now();
    drop(c);
    eprintln!(
        "{kind:?}: closing the handle frees {} of the {rest} bytes it held",
        before - live_alloc::now()
    );
    (rows, released)
}

/// The most bytes a landing of fixed content may add to what stays retained beyond a fresh
/// open once every named owner is released (the caches, the index's page cache and old
/// readers). Measured: under 100 bytes a landing in both name workloads.
const RESIDUAL_PER_LANDING: isize = 512;
/// The same for a landing that adds a doc of three blocks. Measured: about 1,150 bytes a
/// landing; no named owner accounts for it, and the census reports it open.
const CONTENT_RESIDUAL_PER_LANDING: isize = 2 * 1024;

/// r6901: the same-workload census, reconciled. In each workload (reused names, a new view
/// closed per landing, and real content added per landing) what the project's handle retains
/// beyond a fresh open of the same project, less both drift caches, is counted at 0, 5, 24
/// and 96 landings. The views, closed entries and plan heads that both sides hold alike are
/// copied and measured: within the metadata model at every checkpoint. At 24 and 96 every
/// named owner is released in turn and what each frees is reported: the as-of entries (old
/// scopes), the memos, the drift cache (no more than it accounts), the version positions, the
/// proposals' touched blocks, the coverage memo, and the index's page cache. Once they are
/// released, what history leaves retained grows by at most [`RESIDUAL_PER_LANDING`] a landing
/// from 24 to 96 with fixed content, and [`CONTENT_RESIDUAL_PER_LANDING`] with content added.
/// An old reader held from landing 5 frees bytes of its own when it drops, and only then does
/// its workload meet that bound. The index's page cache is the owner that grows: the census
/// reports what releasing it frees at 24 and 96.
#[test]
fn r6901_retained_bytes_census() {
    let _serial = serial();
    let mut plain = None;
    for (kind, reader) in [
        (Kind::Reused, false),
        (Kind::NewClosed, false),
        (Kind::Content, false),
        (Kind::NewClosed, true),
    ] {
        let (rows, released) = census(kind, reader);
        for r in &rows {
            eprintln!(
                "{kind:?} {}: held {} fresh {} excess {} drift {} / {} model {} copied {}: {} open, {} closed views, {} plan heads, {} as-of, {} memo, {} coverage carried",
                r.at,
                r.held,
                r.fresh,
                r.excess(),
                r.drift,
                r.fresh_drift,
                r.model,
                r.copied,
                r.owners.open_views,
                r.owners.closed_views,
                r.owners.plan_heads,
                r.owners.as_of_entries,
                r.owners.memo_entries,
                r.owners.coverage_carried
            );
            assert!(
                r.copied > 0 && r.copied as usize <= r.model,
                "{kind:?} {}: the metadata copied takes {} bytes, the model {}",
                r.at,
                r.copied,
                r.model
            );
        }
        for rel in &released {
            for (what, bytes) in &rel.freed {
                eprintln!("{kind:?} {}: releasing {what} frees {bytes}", rel.at);
            }
            eprintln!(
                "{kind:?} {}: excess once released {}, old reader {:?}",
                rel.at, rel.excess, rel.reader
            );
            let row = rows.iter().find(|r| r.at == rel.at).unwrap();
            let drift = rel.freed.iter().find(|(w, _)| w == "Drift").unwrap().1;
            assert!(
                drift > 0 && drift as usize <= row.drift,
                "{kind:?} {}: the drift cache freed {drift}, accounted {}",
                rel.at,
                row.drift
            );
        }
        let (early, late) = (&released[0], &released[1]);
        if reader {
            // against the same workload run without the reader: its excess at 24 once released
            let (freed, after) = late.reader.expect("the old reader was held");
            let base: &Released = plain.as_ref().expect("the plain run went first");
            let grown = after - base.excess;
            eprintln!(
                "{kind:?} with an old reader: it frees {freed} when dropped; the excess then grew {grown} bytes over 72 landings against the run without it"
            );
            assert!(freed > 0, "{kind:?}: the old reader held bytes of its own");
            assert!(
                late.excess - base.excess > 72 * RESIDUAL_PER_LANDING,
                "{kind:?}: held, the old reader keeps its own state"
            );
            assert!(
                grown <= 72 * RESIDUAL_PER_LANDING,
                "{kind:?}: once the old reader drops, its workload meets the bound: {grown}"
            );
            continue;
        }
        if kind == Kind::NewClosed {
            plain = Some(early.clone());
        }
        let grown = late.excess - early.excess;
        eprintln!(
            "{kind:?}: once released, the excess grew {grown} bytes over 72 landings ({} a landing)",
            grown / 72
        );
        let bound = match kind {
            Kind::Content => CONTENT_RESIDUAL_PER_LANDING,
            Kind::Reused | Kind::NewClosed => RESIDUAL_PER_LANDING,
        };
        assert!(
            grown <= 72 * bound,
            "{kind:?}: the excess grew {grown} bytes from 24 to 96 landings once every named owner was released"
        );
    }
}
