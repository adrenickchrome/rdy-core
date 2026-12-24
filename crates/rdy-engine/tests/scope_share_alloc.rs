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
            if !sites::busy() {
                LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
                mine(layout.size() as isize);
            }
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires.
            let p = unsafe { System.alloc(layout) };
            sites::born(p, layout.size());
            p
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            if !sites::busy() {
                LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
                mine(layout.size() as isize);
            }
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc_zeroed` requires.
            let p = unsafe { System.alloc_zeroed(layout) };
            sites::born(p, layout.size());
            p
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if !sites::busy() {
                LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
                mine(-(layout.size() as isize));
            }
            sites::died(ptr);
            // SAFETY: `ptr` came from `System` with `layout` (every allocation here is System's).
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            if !sites::busy() {
                LIVE.fetch_add(
                    new_size as isize - layout.size() as isize,
                    Ordering::Relaxed,
                );
                mine(new_size as isize - layout.size() as isize);
            }
            // SAFETY: `ptr` came from `System` with `layout`; the caller's new size.
            let p = unsafe { System.realloc(ptr, layout, new_size) };
            sites::moved(ptr, p, layout.size(), new_size);
            p
        }
    }

    /// Where the allocations made while a window is open were made, kept while they live: a
    /// census attributes what stays retained to the code that allocated it. Off (one relaxed
    /// load per call) unless a window is open or allocations of one are still live. The
    /// recorder's own allocations are made and freed while its thread is busy, and the counts
    /// above leave them out, so recording moves no count.
    pub mod sites {
        use std::backtrace::Backtrace;
        use std::collections::HashMap;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        /// Whether new allocations are recorded.
        static OPEN: AtomicBool = AtomicBool::new(false);
        /// Whether they are recorded without where each was made ([`open_plain`]).
        static PLAIN: AtomicBool = AtomicBool::new(false);
        /// Whether any recorded allocation may still be live.
        static ANY: AtomicBool = AtomicBool::new(false);
        /// Each recorded allocation still live: its size and where it was made.
        static LIVE: Mutex<Option<HashMap<usize, (usize, Backtrace)>>> = Mutex::new(None);
        /// While set, the recorded allocations freed meanwhile, kept with where each was made
        /// ([`bury`]).
        static GRAVE: Mutex<Option<Vec<(usize, Backtrace)>>> = Mutex::new(None);

        thread_local! {
            /// Set while this thread records or forgets one (the recording allocates itself).
            static BUSY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }

        /// Whether this thread is inside the recorder: its allocations are the recorder's own.
        pub(super) fn busy() -> bool {
            BUSY.try_with(std::cell::Cell::get).unwrap_or(false)
        }

        /// Runs `f` unless this thread is already inside the recorder (or ending).
        fn guarded(f: impl FnOnce()) {
            let entered = BUSY.try_with(|b| !b.replace(true)).unwrap_or(false);
            if entered {
                f();
                let _ = BUSY.try_with(|b| b.set(false));
            }
        }

        pub(super) fn born(p: *mut u8, size: usize) {
            if p.is_null() || !OPEN.load(Ordering::Relaxed) {
                return;
            }
            guarded(|| {
                let bt = if PLAIN.load(Ordering::Relaxed) {
                    Backtrace::disabled()
                } else {
                    Backtrace::force_capture()
                };
                let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
                live.get_or_insert_with(HashMap::new)
                    .insert(p as usize, (size, bt));
            });
        }

        pub(super) fn died(p: *mut u8) {
            if !ANY.load(Ordering::Relaxed) {
                return;
            }
            guarded(|| {
                let gone = LIVE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_mut()
                    .and_then(|m| m.remove(&(p as usize)));
                if let Some(g) = gone
                    && let Some(grave) = GRAVE.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
                {
                    grave.push(g);
                }
            });
        }

        /// A reallocation: a recorded allocation keeps where it was made; one made before the
        /// window and grown while it is open is recorded with its growth only.
        pub(super) fn moved(from: *mut u8, to: *mut u8, old: usize, size: usize) {
            if !ANY.load(Ordering::Relaxed) || to.is_null() {
                return;
            }
            guarded(|| {
                let open = OPEN.load(Ordering::Relaxed);
                let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
                let Some(m) = live.as_mut() else { return };
                match m.remove(&(from as usize)) {
                    Some((_, bt)) => {
                        m.insert(to as usize, (size, bt));
                    }
                    None if open && size > old => {
                        m.insert(to as usize, (size - old, Backtrace::force_capture()));
                    }
                    None => {}
                }
            });
        }

        /// Starts recording the allocations made from now on (by any thread).
        pub fn open() {
            ANY.store(true, Ordering::SeqCst);
            OPEN.store(true, Ordering::SeqCst);
        }

        #[cfg(feature = "qa-memory-census")]
        /// [`open`], keeping only each allocation's address and size.
        pub fn open_plain() {
            PLAIN.store(true, Ordering::SeqCst);
            open();
        }

        #[cfg(feature = "qa-memory-census")]
        /// Forgets the recorded allocations, after `f` read those still live as (address,
        /// size). `f` runs inside the recorder, as for [`take`].
        pub fn spans<R>(f: impl FnOnce(Vec<(usize, usize)>) -> R) -> Option<R> {
            let mut out = None;
            guarded(|| {
                let m = LIVE.lock().unwrap_or_else(|e| e.into_inner()).take();
                let spans = m
                    .map(|m| m.into_iter().map(|(at, (size, _))| (at, size)).collect())
                    .unwrap_or_default();
                out = Some(f(spans));
            });
            ANY.store(false, Ordering::SeqCst);
            PLAIN.store(false, Ordering::SeqCst);
            out
        }

        /// Stops recording new allocations; those recorded are still forgotten when freed.
        pub fn close() {
            OPEN.store(false, Ordering::SeqCst);
        }

        /// Forgets the recorded allocations still live, after `f` read them as (size, where
        /// it was made). `f` runs inside the recorder: what it allocates is not counted, so what
        /// it returns is dropped with [`drop_uncounted`].
        pub fn take<R>(f: impl FnOnce(Vec<(usize, String)>) -> R) -> Option<R> {
            let mut out = None;
            guarded(|| {
                let m = LIVE.lock().unwrap_or_else(|e| e.into_inner()).take();
                let live = m
                    .map(|m| {
                        m.into_values()
                            .map(|(size, bt)| (size, format!("{bt}")))
                            .collect()
                    })
                    .unwrap_or_default();
                out = Some(f(live));
            });
            ANY.store(false, Ordering::SeqCst);
            out
        }

        /// Starts keeping the recorded allocations freed from now on, with where each was made.
        pub fn bury() {
            guarded(|| {
                *GRAVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(vec![]);
            });
        }

        /// Stops keeping freed allocations, after `f` read those kept since [`bury`] as (size,
        /// where it was made). `f` runs inside the recorder, as for [`take`].
        pub fn unbury<R>(f: impl FnOnce(Vec<(usize, String)>) -> R) -> Option<R> {
            let mut out = None;
            guarded(|| {
                let g = GRAVE.lock().unwrap_or_else(|e| e.into_inner()).take();
                let freed = g
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(size, bt)| (size, format!("{bt}")))
                    .collect();
                out = Some(f(freed));
            });
            out
        }

        /// Drops `v`, made inside the recorder, as the recorder: uncounted.
        pub fn drop_uncounted<T>(v: T) {
            let mut v = Some(v);
            guarded(|| drop(v.take()));
            assert!(v.is_none(), "dropped inside the recorder");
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

/// The first landing whose allocations the content run records: in a deep run the first after
/// the release at 24, else the first of the last 12.
fn first_recorded() -> usize {
    if std::env::var("RDY_QA_DEEP").is_ok_and(|v| v == "1") {
        CENSUS_AT[2] + 1
    } else {
        CENSUS_AT[3] - 11
    }
}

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

/// Copies the project at `root`, whose store is open, to `to`. The caller writes nothing
/// meanwhile. Any file that cannot be copied panics.
///
/// It leaves out exactly two paths, the files the open store holds locked: Windows' byte-range
/// locks are mandatory, so no second handle reads them. `.rdy/store/lock` is the store's process
/// lock, and `.rdy/store/index.redb` is derived from the log: an open of the copy rebuilds it.
/// Both are matched from the project's root.
fn copy_open_project(root: &std::path::Path, to: &std::path::Path) {
    use std::path::Path;
    fn walk(root: &Path, from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let path = e.path();
            let rel = path.strip_prefix(root).unwrap();
            if rel == Path::new(".rdy/store/lock") || rel == Path::new(".rdy/store/index.redb") {
                continue;
            }
            let dest = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                walk(root, &path, &dest);
            } else if e.file_type().unwrap().is_file() {
                std::fs::copy(&path, dest)
                    .unwrap_or_else(|x| panic!("copy {}: {x}", path.display()));
            }
        }
    }
    walk(root, root, to);
}

/// A digest of what a copy of the census's project shares with it at a checkpoint: the log's
/// end, every ref, and what the checkpoint's reads give (canon, the review views and the
/// tensions' ids). It holds no heap, so keeping it moves no count.
fn checkpoint(r: &Rdy) -> Hash {
    let st = r.read();
    let blocks =
        |scope: Scope| -> Vec<Block> { st.materialized(&scope).unwrap().iter().cloned().collect() };
    let reviews: Vec<Vec<Block>> = (0..REVIEWS)
        .map(|k| blocks(Scope::View(format!("review-{k}"))))
        .collect();
    let tensions: Vec<Hash> = st.tensions().unwrap().iter().map(|t| t.id).collect();
    let seen = (
        r.store().log_end(),
        st.reader().refs_with_prefix("").unwrap(),
        blocks(Scope::Canon),
        reviews,
        tensions,
    );
    Hash::of(&serde_json::to_vec(&seen).unwrap())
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
    /// The briefing records the handle's registry holds, and their entries (`Rdy::briefs`).
    briefs: (usize, usize),
    /// The bytes the index database's page cache holds, as redb measures them.
    index_cache: usize,
    /// The view names whose included set the store's readers keep.
    included_sets: usize,
}

impl Row {
    /// What history leaves retained beyond a fresh open's, less both drift caches.
    fn excess(&self) -> isize {
        (self.held - self.drift as isize) - (self.fresh - self.fresh_drift as isize)
    }
}

/// The bytes a fresh open of a copy of `c`'s project retains after the checkpoint's reads (no
/// old scope), its drift cache's accounted bytes and the copy's [`checkpoint`]; with
/// `reindexed`, the copy is reindexed first, as the census's handle was, so both hold an index
/// database just rebuilt. The copy comes without an index, so one open before the count builds
/// it: the open counted here reads an index already built, as the census's handle does.
fn fresh_open(c: &Census, reindexed: bool) -> (isize, usize, Hash) {
    let copy = tempfile::tempdir().unwrap();
    copy_open_project(c.r.root(), copy.path());
    Rdy::open(copy.path()).unwrap().close().unwrap();
    let start = live_alloc::now();
    let mut r = Rdy::open(copy.path()).unwrap();
    if reindexed {
        r.reindex().unwrap();
    }
    reads(&r, None);
    let held = live_alloc::now() - start;
    let drift = r.read().drift_cache_stats().map_or(0, |s| s.bytes);
    let state = checkpoint(&r);
    r.close().unwrap();
    (held, drift, state)
}

/// What a census frees at a checkpoint, owner by owner, each alone: what freeing it gives back
/// with every owner before it already released. The order puts each owner before those that
/// would drop it too: a republish would drop a state's caches, and a reindex republishes the
/// state and empties canon's version steps.
///
/// The old reader and the published state are each released a cell kind at a time
/// ([`ReadState::CELL_KINDS`]): a copy that keeps every cell first (what it frees is what a copy
/// does not take), then a copy with one more kind empty, each in the last one's place, and last
/// the rest (the reader dropped; the state republished whole on the same index).
const RELEASES: [&str; 26] = [
    "open batch sealed",
    "as-of and proposal-version entries (old scopes)",
    "landing-read memos",
    "drift text cache",
    "version positions",
    "proposals' touched blocks",
    "coverage memo (its own entries)",
    "coverage inputs carried from older states",
    "canon's version steps",
    "store's landing snapshot maps",
    "logged state",
    "old reader: copied (every cell kept)",
    "old reader: tension set",
    "old reader: graphs",
    "old reader: builds",
    "old reader: materializations",
    "old reader: the rest (dropped)",
    "published state: copied (every cell kept)",
    "published state: tension set",
    "published state: graphs",
    "published state: builds",
    "published state: materializations",
    "published state: the rest (republished on the same index)",
    "republished again (nothing built)",
    "index database (reindex)",
    "the fresh open's reads",
];

/// The cell kinds in the order [`RELEASES`] empties them, none (a copy) first.
fn cell_steps() -> impl Iterator<Item = Option<&'static str>> {
    std::iter::once(None).chain(ReadState::CELL_KINDS.iter().copied().map(Some))
}

/// What a census released at a checkpoint.
#[derive(Debug, Clone)]
struct Released {
    at: usize,
    /// What each step of [`RELEASES`] freed, in that order.
    freed: Vec<(&'static str, isize)>,
    /// Whether the logged state was the published state (then it held nothing of its own).
    logged_published: bool,
    /// The excess once every owner is released and the fresh open's reads are made again.
    excess: isize,
    /// At the last checkpoint of a tracked run: the allocations made in the recorded window
    /// that are still live after this checkpoint's release, by owner
    /// ([`attribute`]). Made inside the recorder: dropped with `drop_uncounted`.
    survivors: Option<Survivors>,
    /// At the last checkpoint of a tracked run: the allocations of the same window that the
    /// index database's release (the reindex) freed, by owner ([`attribute`]).
    reindexed: Option<Survivors>,
    /// The bytes the page cache of the old reader's index database held before its release,
    /// as redb counts them (0: no old reader).
    reader_index_cache: usize,
    /// With an old reader whose landings were tracked: the allocations of that window its last
    /// step (the drop) freed, by owner ([`attribute`]).
    reader_dropped: Option<Survivors>,
}

impl Released {
    /// What step `what` of [`RELEASES`] freed.
    fn freed(&self, what: &str) -> isize {
        self.freed
            .iter()
            .find(|(w, _)| *w == what)
            .unwrap_or_else(|| panic!("no step {what:?}"))
            .1
    }

    /// What the steps of [`RELEASES`] named `of: ...` freed, in order.
    fn parts(&self, of: &str) -> Vec<(&'static str, isize)> {
        self.freed
            .iter()
            .filter(|(w, _)| w.strip_prefix(of).is_some_and(|r| r.starts_with(": ")))
            .copied()
            .collect()
    }
}

/// One frame of a backtrace as [`std::backtrace::Backtrace`] prints it, by its function's path.
/// A build whose frames carry their symbols' full paths (Linux's, and the gate's, which has no
/// line tables) prints the path itself. A build that reads its frames' names from line tables
/// (macOS's debug builds) prints a function's name alone (`flush`, `set_at`,
/// `{closure#0}`), with its source file on the next line: the path is then read from that file,
/// its package's directory and its module's file (`.../crates/rdy-store/src/store.rs` gives
/// `rdy_store::store`, `.../redb-4.3.0/src/db.rs` gives `redb::db`, `./tests/<name>.rs` this
/// test's own crate). Such a path holds no type: a method has its file's module, not its type's.
struct Frame {
    /// The function's path, without a leading `<`.
    path: String,
    /// Whether the path was read from the frame's source file (the printed name was bare).
    bare: bool,
}

/// The frames of `bt`, innermost first.
fn frames(bt: &str) -> Vec<Frame> {
    let mut named: Vec<(&str, Option<&str>)> = vec![];
    for line in bt.lines().map(str::trim) {
        if let Some(at) = line.strip_prefix("at ") {
            if let Some(last) = named.last_mut() {
                last.1.get_or_insert(at);
            }
        } else if let Some((n, name)) = line.split_once(": ")
            && n.parse::<usize>().is_ok()
        {
            named.push((name.trim_start_matches('<'), None));
        }
    }
    named
        .into_iter()
        .map(|(name, at)| {
            let head = name.split(['<', ' ']).next().unwrap_or(name);
            match at.and_then(module_of) {
                Some(module) if !head.contains("::") => Frame {
                    path: format!("{module}::{name}"),
                    bare: true,
                },
                _ => Frame {
                    path: name.to_string(),
                    bare: false,
                },
            }
        })
        .collect()
}

/// The module of the source file a frame prints (`<file>:<line>:<column>`): the crate is the
/// package directory before the last `src/` (its version cut off, `-` read as `_`; none: this
/// test's package) or the test named after the last `tests/`, whichever comes later.
fn module_of(at: &str) -> Option<String> {
    let file = at.rsplitn(3, ':').nth(2).unwrap_or(at).replace('\\', "/");
    let file = format!("/{}", file.strip_suffix(".rs")?.trim_start_matches("./"));
    let (src, tests) = (file.rfind("/src/"), file.rfind("/tests/"));
    let mut parts: Vec<&str> = match (src, tests) {
        (Some(s), t) if t.is_none_or(|t| t < s) => {
            let package = file[..s].rsplit('/').next().unwrap_or("");
            let package = match package.rsplit_once('-') {
                Some((name, version)) if version.starts_with(|c: char| c.is_ascii_digit()) => name,
                _ if package.is_empty() => env!("CARGO_PKG_NAME"),
                _ => package,
            };
            std::iter::once(package)
                .chain(file[s + "/src/".len()..].split('/'))
                .collect()
        }
        (_, Some(t)) => file[t + "/tests/".len()..].split('/').collect(),
        _ => return None,
    };
    if parts.len() > 1 && ["mod", "lib", "main"].contains(parts.last()?) {
        parts.pop();
    }
    Some(parts.join("::").replace('-', "_"))
}

/// The global allocator's entry points: the frames above the innermost of them are the
/// recorder's own.
const ALLOC_SHIMS: &[&str] = &[
    "__rust_alloc",
    "__rust_alloc_zeroed",
    "__rust_realloc",
    "__rg_alloc",
    "__rg_alloc_zeroed",
    "__rg_realloc",
];

/// The named owners of retained allocations: a frame is the owner's when its path is in the
/// module and, if names are given, a segment of the path after the module is one of them (a
/// type, a function or a method). `but` names the functions of the module's file that belong to
/// another type's impl, which a bare frame cannot tell apart (its path holds no type).
struct Owner {
    module: &'static str,
    names: &'static [&'static str],
    but: &'static [&'static str],
    owner: &'static str,
}

const OWNERS: &[Owner] = &[
    // `MapCache`'s tables: emptied, they keep their capacity, bounded by the most entries its
    // byte budget held at once
    Owner {
        module: "rdy_store::snapshot",
        names: &[],
        but: &[],
        owner: "store's landing snapshot maps (table capacity)",
    },
    // the included set the store's readers cache per view name (`ReaderShared::sets`), each set
    // shared with the state's view entry: a reindex clears it, and its table keeps its capacity
    // (an optimized build inlines the first two into `set_at`, which reads a set to cache it).
    // `included_at` and `set_at` are `StoreReader`'s, written in `rdy_store::view`.
    Owner {
        module: "rdy_store::store",
        names: &["cache_set", "IncludedSets", "included_at", "set_at"],
        but: &[],
        owner: "store's included sets by view name",
    },
    Owner {
        module: "rdy_store::view",
        names: &["included_at", "set_at"],
        but: &[],
        owner: "store's included sets by view name",
    },
    // the index database's own: its page cache and the state of its open file
    Owner {
        module: "redb",
        names: &[],
        but: &[],
        owner: "index database (redb)",
    },
    // the features the store records once, when a write first uses one: a closed set
    // (`rdy_store::format`), kept for the store's life
    Owner {
        module: "rdy_store::format",
        names: &["merged"],
        but: &[],
        owner: "store's features (recorded on first use)",
    },
    Owner {
        module: "rdy_store::store",
        names: &["first_use_items", "first_use"],
        but: &[],
        owner: "store's features (recorded on first use)",
    },
    // a held batch's frames, kept by the store as its last batch once sealed
    // (`Store::last_batch`): one batch's. `acknowledge` collects its logical kinds
    // into that field; the older append path used `append_held`.
    Owner {
        module: "rdy_store::store",
        names: &["append_held", "acknowledge"],
        but: &[],
        owner: "store's last batch (its frames)",
    },
    // the records of created blocks each write registers (`Rdy::briefs`); the briefing reads
    // written in the same file are `ReadState`'s
    Owner {
        module: "rdy_engine::brief",
        names: &[],
        but: &["brief", "brief_ids", "brief_page", "brief_coverage"],
        owner: "brief registry",
    },
];

impl Owner {
    fn holds(&self, f: &Frame) -> bool {
        let Some(rest) = f.path.strip_prefix(self.module) else {
            return false;
        };
        let Some(rest) = rest.strip_prefix("::") else {
            return rest.is_empty() && self.names.is_empty();
        };
        let segment = |s: &str| s.split(['<', '>', ' ']).next().unwrap_or("").to_owned();
        let mut segments = rest.split("::").map(segment);
        if f.bare && (rest.starts_with('{') || self.but.contains(&segment(rest).as_str())) {
            // a bare closure's path holds neither its type nor its function: the function's
            // frame, outward, decides
            return false;
        }
        self.names.is_empty() || segments.any(|s| self.names.contains(&s.as_str()))
    }
}

/// The owner of an allocation that stays live after every release: the innermost frame of a
/// named owner's code ([`OWNERS`]), read from the innermost frame out (`None`: no named owner),
/// past the recorder's own frames. Frames are read by their paths ([`Frame`]), which every
/// build profile and platform prints. A frame of this test is its own names only when no frame
/// of rdy's code (but rdy-model's types) is inside it.
fn owner_of(bt: &str) -> Option<&'static str> {
    let frames = frames(bt);
    let shim = frames
        .iter()
        .position(|f| ALLOC_SHIMS.contains(&f.path.rsplit("::").next().unwrap_or(&f.path)));
    let mut in_rdy = false;
    for f in &frames[shim.map_or(0, |i| i + 1)..] {
        let name = f.path.as_str();
        if name.starts_with("scope_share_alloc::live_alloc") {
            // the recorder itself, innermost
            continue;
        }
        if let Some(o) = OWNERS.iter().find(|o| o.holds(f)) {
            return Some(o.owner);
        }
        if name.starts_with("scope_share_alloc::") {
            // the landing and version names the test keeps ([`Census::own_bytes`])
            return (!in_rdy).then_some("the test's own names");
        }
        if name.starts_with("rdy_") && !name.starts_with("rdy_model::") {
            in_rdy = true;
        }
    }
    None
}

/// The innermost frame of rdy's code or of the index database's, by its path ([`Frame`]): how
/// the census prints an allocation of no named owner.
fn first_frame(bt: &str) -> String {
    frames(bt)
        .into_iter()
        .map(|f| f.path)
        .find(|name| {
            (name.starts_with("rdy_") || name.starts_with("redb::"))
                && !name.starts_with("rdy_model::")
        })
        .unwrap_or_else(|| "(no frame of rdy's)".into())
}

/// Sorts what the window left live by owner: (owner, bytes, allocations), and those of no
/// named owner with where each was made.
type Survivors = (Vec<(&'static str, usize, usize)>, Vec<(usize, String)>);

fn attribute(live: Vec<(usize, String)>) -> Survivors {
    let mut by: BTreeMap<&'static str, (usize, usize)> = BTreeMap::new();
    let mut unattributed = vec![];
    for (size, text) in live {
        match owner_of(&text) {
            Some(o) => {
                let e = by.entry(o).or_default();
                e.0 += size;
                e.1 += 1;
            }
            None => unattributed.push((size, text)),
        }
    }
    (
        by.into_iter().map(|(o, (b, n))| (o, b, n)).collect(),
        unattributed,
    )
}

/// The bytes `f` frees (what was live before it less what is live after).
fn freed_by(f: impl FnOnce()) -> isize {
    let before = live_alloc::now();
    f();
    before - live_alloc::now()
}

/// Releases every owner of `c`'s handle in the order of [`RELEASES`], and `old` with them.
fn release_all(c: &mut Census, old: Option<std::sync::Arc<ReadState>>) -> Released {
    use rdy_engine::tensions::set::CacheOwner;
    let mut freed = vec![];
    let mut steps = RELEASES.iter();
    let mut push = |n: isize| freed.push((*steps.next().unwrap(), n));
    push(freed_by(|| c.r.seal_open().unwrap()));
    let st = c.r.read();
    for owner in [
        CacheOwner::AsOf,
        CacheOwner::Memo,
        CacheOwner::Drift,
        CacheOwner::Vpos,
        CacheOwner::ProposalTouched,
        CacheOwner::Coverage,
        CacheOwner::CoverageCarried,
        CacheOwner::CanonSteps,
        CacheOwner::StoreMaps,
    ] {
        push(freed_by(|| st.release_cache_for_tests(owner)));
    }
    let logged = c.r.take_logged_for_tests();
    let logged_published = logged
        .as_ref()
        .is_some_and(|l| std::sync::Arc::ptr_eq(l, &st));
    drop(st);
    push(freed_by(|| drop(logged)));
    // the old reader, a cell kind at a time: each copy takes the last one's place, and nothing
    // else holds the state it replaces (its weak handle, dropped inside the step, would keep
    // the state's own allocation)
    let reader_index_cache = old.as_ref().map_or(0, |o| o.reader().index_cache_bytes());
    let mut old = old;
    for kind in cell_steps() {
        push(freed_by(|| {
            if let Some(o) = old.take() {
                let next = std::sync::Arc::new(o.emptied_for_tests(kind));
                let gone = std::sync::Arc::downgrade(&o);
                drop(o);
                assert!(
                    gone.upgrade().is_none(),
                    "nothing else holds the old reader's state"
                );
                drop(gone);
                old = Some(next);
            }
        }));
    }
    live_alloc::sites::bury();
    push(freed_by(|| {
        if let Some(o) = old.take() {
            let gone = std::sync::Arc::downgrade(&o);
            drop(o);
            assert!(
                gone.upgrade().is_none(),
                "nothing else holds the old reader's state"
            );
        }
    }));
    // made inside the recorder, uncounted: the census copies it once it has counted
    let reader_dropped = live_alloc::sites::unbury(attribute);
    // the published state, a cell kind at a time, then the rest
    for kind in cell_steps() {
        push(freed_by(|| c.r.publish_emptied_for_tests(kind)));
    }
    push(freed_by(|| c.r.republish_for_tests().unwrap()));
    push(freed_by(|| c.r.republish_for_tests().unwrap()));
    live_alloc::sites::bury();
    push(freed_by(|| c.r.reindex().unwrap()));
    // made inside the recorder, uncounted: the census copies it once it has counted
    let reindexed = live_alloc::sites::unbury(attribute);
    push(freed_by(|| reads(&c.r, None)));
    Released {
        at: 0,
        freed,
        logged_published,
        excess: 0,
        survivors: None,
        reindexed: reindexed.filter(|(named, unnamed)| !named.is_empty() || !unnamed.is_empty()),
        reader_index_cache,
        reader_dropped: reader_dropped
            .filter(|(named, unnamed)| !named.is_empty() || !unnamed.is_empty()),
    }
}

/// The census of workload `kind` to landing 96: a row at each checkpoint, and at 24 and 96,
/// after the row, every owner released ([`release_all`]). With `reader`, a state read at landing
/// 5 is held until the last release. With `window`, the landings `first..=last` keep where each
/// allocation they make was made while it lives ([`live_alloc::sites`]), and the last release
/// sorts those still live by owner.
fn census(kind: Kind, reader: bool, window: Option<(usize, usize)>) -> (Vec<Row>, Vec<Released>) {
    let start = live_alloc::now();
    let mut c = Census::new(kind);
    reads(&c.r, None);
    let mut rows = vec![];
    let mut released = vec![];
    let mut old = None;
    let mut before: Option<std::sync::Weak<ReadState>> = None;
    let row = |c: &Census, at: usize| -> Row {
        let held = live_alloc::now() - start - c.own_bytes() as isize;
        let index_cache = c.r.read().reader().index_cache_bytes();
        let included_sets = c.r.read().reader().included_sets_for_tests().len();
        let owners = c.r.read().retained_owners_for_tests();
        let drift = owners.drift.map_or(0, |d| d.bytes);
        let (fresh, fresh_drift, copied_state) = fresh_open(c, false);
        let st = c.r.read();
        let mut copy = None;
        let copied = live_alloc::kept_by(|| copy = Some(st.metadata_copy_for_tests()));
        drop(copy);
        let row = Row {
            at,
            held,
            fresh,
            drift,
            fresh_drift,
            model: owners.metadata_bytes(),
            copied,
            owners,
            briefs: (c.r.briefs().len(), c.r.briefs().entries()),
            index_cache,
            included_sets,
        };
        // after every count of the row: these reads move none of them
        assert_eq!(checkpoint(&c.r), copied_state, "landing {at}: the copy");
        row
    };
    for i in 0..=CENSUS_AT[3] {
        if window.is_some_and(|(first, _)| first == i) {
            live_alloc::sites::open();
        }
        if i > 0 {
            c.land_one(i);
        }
        if window.is_some_and(|(_, last)| last == i) {
            live_alloc::sites::close();
        }
        if i == 5 && reader {
            old = Some(c.r.read());
        }
        if !CENSUS_AT.contains(&i) {
            continue;
        }
        // no older state outlives the checkpoint after it (but an old reader's own)
        if let Some(w) = before.take() {
            assert!(
                w.upgrade().is_none(),
                "{kind:?} {i}: a state published at the last checkpoint is still held"
            );
        }
        // (none at the last: a weak handle keeps its state's allocation until it drops)
        if !(reader && i == 5) && i < CENSUS_AT[3] {
            before = Some(std::sync::Arc::downgrade(&c.r.read()));
        }
        rows.push(row(&c, i));
        if i < 24 {
            continue;
        }
        let last = i == CENSUS_AT[3];
        let mut rel = release_all(&mut c, if last { old.take() } else { None });
        // the fresh copy is reindexed too: both hold an index database just rebuilt
        let fresh = fresh_open(&c, true);
        let held = live_alloc::now() - start - c.own_bytes() as isize;
        let drift = c.r.read().drift_cache_stats().map_or(0, |d| d.bytes) as isize;
        rel.excess = (held - drift) - (fresh.0 - fresh.1 as isize);
        if let Some(r) = rel.reindexed.take() {
            rel.reindexed = Some(r.clone());
            live_alloc::sites::drop_uncounted(r);
        }
        if let Some(r) = rel.reader_dropped.take() {
            rel.reader_dropped = Some(r.clone());
            live_alloc::sites::drop_uncounted(r);
        }
        rel.at = i;
        if last
            && window.is_some()
            && let Some(sv) = live_alloc::sites::take(attribute)
        {
            // a counted copy: what the recorder made is dropped as it was made, uncounted
            rel.survivors = Some(sv.clone());
            live_alloc::sites::drop_uncounted(sv);
        }
        // after every count of the release, as for the row
        assert_eq!(checkpoint(&c.r), fresh.2, "landing {i}: the reindexed copy");
        released.push(rel);
        // the release published states of its own
        if !last {
            before = Some(std::sync::Arc::downgrade(&c.r.read()));
        }
    }
    let rest = live_alloc::now() - start - c.own_bytes() as isize;
    let freed = freed_by(|| drop(c));
    eprintln!("{kind:?}: closing the handle frees {freed} of the {rest} bytes it held");
    (rows, released)
}

/// One census run: its workload, whether it held an old reader from landing 5, its rows and
/// its releases.
struct Run {
    kind: Kind,
    reader: bool,
    rows: Vec<Row>,
    released: Vec<Released>,
}

/// The census's four runs, made once and read by each census pin under the binary's lock:
/// reused names, a new view closed per landing, real content added per landing, and the second
/// workload again with an old reader held from landing 5 to the release at 96. Where each
/// allocation is made is kept from [`first_recorded`] to 96 in the run that adds content, which
/// takes the path a new view closed per landing takes too, and over landings 1 to 5 (the old
/// reader's) in both runs of the second workload: the recorder captures a backtrace for each
/// allocation, so these windows keep the binary's time down.
fn runs() -> &'static [Run] {
    static RUNS: std::sync::OnceLock<Vec<Run>> = std::sync::OnceLock::new();
    RUNS.get_or_init(|| {
        [
            (Kind::Reused, false),
            (Kind::NewClosed, false),
            (Kind::Content, false),
            (Kind::NewClosed, true),
        ]
        .into_iter()
        .map(|(kind, reader)| {
            let window = match kind {
                Kind::Content => Some((first_recorded(), CENSUS_AT[3])),
                Kind::NewClosed => Some((1, 5)),
                Kind::Reused => None,
            };
            let (rows, released) = census(kind, reader, window);
            Run {
                kind,
                reader,
                rows,
                released,
            }
        })
        .collect()
    })
}

/// The run of workload `kind`, with or without the old reader.
fn run_of(kind: Kind, reader: bool) -> &'static Run {
    runs()
        .iter()
        .find(|r| r.kind == kind && r.reader == reader)
        .unwrap()
}

/// Prints what each step of a release freed.
fn print_release(kind: Kind, reader: bool, rel: &Released) {
    for (what, bytes) in &rel.freed {
        eprintln!(
            "{kind:?}{} {}: releasing {what} frees {bytes}",
            if reader { " (reader)" } else { "" },
            rel.at
        );
    }
}

/// r6901: the same-workload census, reconciled owner by owner. In each workload (reused names,
/// a new view closed per landing, and real content added per landing) what the project's handle
/// retains beyond a fresh open of the same project, less both drift caches, is counted at 0, 5,
/// 24 and 96 landings, with the owners counted apart. The views, closed entries and plan heads
/// are copied and measured: within the metadata model at every checkpoint. No state published
/// at one checkpoint is held at the next. The brief registry and the store's snapshot maps stay
/// within their caps. At 24 and 96 every owner is released alone, in turn ([`RELEASES`]), and
/// what each frees is reported: the drift cache frees no more than it accounts, and the index
/// database is released with every other owner already released (canon's steps emptied, the
/// state republished on the same index). In the content run, where each allocation of the
/// recorded landings ([`first_recorded`] to 96) was made is kept while it lives: every
/// allocation of those landings that the index database's release frees belongs to the database
/// (redb) or to the store's included sets by view name, and after the release at 96 every one
/// still live belongs to a named owner. An old reader held from landing 5 frees bytes of its
/// own when it drops; landings 1 to 5, the reader's, keep where each allocation they make was
/// made, and once the reader drops and every owner is released at 96, every one still live
/// belongs to a named owner. Its excess at 96 is reported beside the same workload's run
/// without it.
#[test]
fn r6901_retained_bytes_census() {
    let _serial = serial();
    let plain = &run_of(Kind::NewClosed, false).released;
    let recorded = CENSUS_AT[3] - first_recorded() + 1;
    for run in runs() {
        let (kind, reader, rows, released) = (run.kind, run.reader, &run.rows, &run.released);
        // the run whose last landings are tracked
        let tracked = kind == Kind::Content;
        for r in rows {
            eprintln!(
                "{kind:?} {}: held {} fresh {} excess {} drift {} / {} model {} copied {}: {} open, {} closed views, {} plan heads, {} as-of, {} memo, {} coverage carried, store maps {} / {} B, briefs {} / {} entries, index cache {} B, included sets {}",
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
                r.owners.coverage_carried,
                r.owners.store_map_entries,
                r.owners.store_map_bytes,
                r.briefs.0,
                r.briefs.1,
                r.index_cache,
                r.included_sets,
            );
            assert!(
                r.copied > 0 && r.copied as usize <= r.model,
                "{kind:?} {}: the metadata copied takes {} bytes, the model {}",
                r.at,
                r.copied,
                r.model
            );
        }
        for rel in released {
            print_release(kind, reader, rel);
            eprintln!(
                "{kind:?} {}: the logged state was the published one: {}; excess once released {}",
                rel.at, rel.logged_published, rel.excess
            );
            let row = rows.iter().find(|r| r.at == rel.at).unwrap();
            let drift = rel.freed("drift text cache");
            assert!(
                drift > 0 && drift as usize <= row.drift,
                "{kind:?} {}: the drift cache freed {drift}, accounted {}",
                rel.at,
                row.drift
            );
            let (named, unnamed) = rel.survivors.clone().unwrap_or_default();
            for (owner, bytes, n) in &named {
                eprintln!(
                    "{kind:?} {}: still live from the window: {owner}: {bytes} B in {n}",
                    rel.at
                );
            }
            if let Some((named, unnamed)) = &rel.reindexed {
                for (owner, bytes, n) in named {
                    eprintln!(
                        "{kind:?} {}: the reindex freed from the window: {owner}: {bytes} B in {n}",
                        rel.at
                    );
                }
                let mut by: BTreeMap<String, (usize, usize)> = BTreeMap::new();
                for (size, bt) in unnamed {
                    let e = by.entry(first_frame(bt)).or_default();
                    e.0 += size;
                    e.1 += 1;
                }
                for (frame, (bytes, n)) in by {
                    eprintln!(
                        "{kind:?} {}: the reindex freed from the window, no named owner: {bytes} B in {n}, innermost at {frame}",
                        rel.at
                    );
                }
            }
            for (size, bt) in &unnamed {
                eprintln!(
                    "{kind:?} {}: still live from the window, no named owner: {size} B made at\n{bt}",
                    rel.at
                );
            }
        }
        let (early, late) = (&released[0], &released[1]);
        if reader {
            // two runs of one workload differ by their hash seeds (and so by their tables'
            // capacities): the plain run's excess at 96 is reported beside, not compared
            let base = &plain[1];
            let freed: isize = late.parts("old reader").iter().map(|p| p.1).sum();
            eprintln!(
                "{kind:?} with an old reader: it frees {freed} when dropped; the excess at 96 is then {} (the run without it: {})",
                late.excess, base.excess
            );
            assert!(freed > 0, "{kind:?}: the old reader held bytes of its own");
            let (_, unnamed) = late
                .survivors
                .as_ref()
                .expect("the reader's landings were tracked");
            assert!(
                unnamed.is_empty(),
                "{kind:?}: {} allocations of the old reader's landings stay live after it dropped and every owner was released, with no named owner",
                unnamed.len()
            );
            continue;
        }
        eprintln!(
            "{kind:?}: once released, the excess grew {} bytes over 72 landings",
            late.excess - early.excess
        );
        let last = rows.last().unwrap();
        for r in rows {
            assert!(
                r.index_cache <= rdy_store::index::INDEX_CACHE_BYTES
                    && r.included_sets <= rdy_store::StoreReader::INCLUDED_SETS_MAX,
                "{kind:?} {}: index cache {} B, {} included sets",
                r.at,
                r.index_cache,
                r.included_sets
            );
        }
        assert!(
            last.briefs.0 <= rdy_engine::brief::BRIEF_REGISTRY_CAP
                && last.briefs.1 <= rdy_engine::brief::BRIEF_REGISTRY_ENTRIES,
            "{kind:?}: {:?}",
            last.briefs
        );
        assert!(
            last.owners.store_map_bytes <= rdy_store::snapshot::MAP_CACHE_BYTES,
            "{kind:?}: {:?}",
            last.owners
        );
        if !tracked {
            continue;
        }
        let (_, freed_unnamed) = late
            .reindexed
            .as_ref()
            .expect("the reindex freed the window's");
        assert!(
            freed_unnamed.is_empty(),
            "{kind:?}: the index database's release freed {} allocations of the {recorded} landings with no named owner",
            freed_unnamed.len()
        );
        let (named, unnamed) = late.survivors.as_ref().expect("the run was tracked");
        let rdy_bytes: usize = named
            .iter()
            .filter(|(o, ..)| *o != "the test's own names")
            .map(|(_, b, _)| b)
            .sum();
        eprintln!(
            "{kind:?}: of the {recorded} landings' allocations, {rdy_bytes} bytes stay live with named owners of rdy's (the excess grew {})",
            late.excess - early.excess
        );
        assert!(
            unnamed.is_empty(),
            "{kind:?}: {} allocations of the {recorded} landings stay live after every release with no named owner; first allocation: {:#?}",
            unnamed.len(),
            unnamed.first()
        );
    }
}

/// r6913: how far apart two releases of the same state's metadata may fall: two republishes of
/// a state with nothing built differ by up to 4,128 B (the layouts of its maps' tables), so a
/// copy or a remainder past twice that is a value the four cell kinds missed.
const REPUBLISH_NOISE: isize = 8 * 1024;

/// r6913: the published state's release, split by cell kind ([`ReadState::CELL_KINDS`]). At 24
/// and 96 in every census run, the published state is replaced by a copy that keeps every cell,
/// then by copies with its tension set, its graphs, its builds' other values and its
/// materializations emptied in turn, and last republished whole on the same index. What each
/// step frees is what that kind alone held: each kind holds bytes, and the four reconcile the
/// state's whole release, since the copy and the remainder each free no more than a republish
/// of a state with nothing built does ([`REPUBLISH_NOISE`]).
#[test]
fn r6913_published_state_release_by_cell_kind() {
    let _serial = serial();
    for run in runs() {
        for r in &run.rows {
            eprintln!(
                "{:?} {} {}: index cache {} B, included sets {}",
                run.kind, run.reader, r.at, r.index_cache, r.included_sets
            );
        }
        for rel in &run.released {
            let parts = rel.parts("published state");
            assert_eq!(parts.len(), ReadState::CELL_KINDS.len() + 2);
            let total: isize = parts.iter().map(|p| p.1).sum();
            for (what, bytes) in &parts {
                eprintln!(
                    "{:?} {} {}: {what} frees {bytes}",
                    run.kind, run.reader, rel.at
                );
            }
            eprintln!(
                "{:?} {} {}: the published state frees {total} in all; republished again: {}",
                run.kind,
                run.reader,
                rel.at,
                rel.freed("republished again (nothing built)")
            );
            let (copy, rest) = (parts[0], parts[parts.len() - 1]);
            for (what, bytes) in [copy, rest] {
                assert!(
                    bytes.abs() <= REPUBLISH_NOISE,
                    "{:?} {}: {what} frees {bytes}: a value no cell kind counts",
                    run.kind,
                    rel.at
                );
            }
            for (what, bytes) in &parts[1..parts.len() - 1] {
                assert!(
                    *bytes > 0,
                    "{:?} {}: {what} frees {bytes}",
                    run.kind,
                    rel.at
                );
            }
        }
    }
}

/// r6913: the old reader's release, reconciled at one checkpoint. In the second workload's run
/// with an old reader (held from landing 5), the reader is released at 96 a cell kind at a time
/// and then dropped:
/// - each of its cell kinds holds bytes of its own, and its drop frees its index database's
///   pages: of the allocations its landings (1 to 5) made, the drop frees some of the index
///   database's (redb), the database the reindex at 24 replaced, which the reader alone keeps
///   open;
/// - the run without the reader tracks the same landings (1 to 5): at the same checkpoint, 96,
///   once every owner is released, what those landings leave live is the same in both runs,
///   owner by owner, bytes and allocations, and none of it is without a named owner. Holding
///   the reader leaves nothing behind once it drops.
#[test]
fn r6913_reader_release_reconciles_at_one_checkpoint() {
    let _serial = serial();
    let with = run_of(Kind::NewClosed, true);
    let without = run_of(Kind::NewClosed, false);
    let (w, wo) = (&with.released[1], &without.released[1]);
    assert_eq!((w.at, wo.at), (CENSUS_AT[3], CENSUS_AT[3]));
    let parts = w.parts("old reader");
    assert_eq!(parts.len(), ReadState::CELL_KINDS.len() + 2);
    for (what, bytes) in &parts {
        eprintln!("reader 96: {what} frees {bytes}");
    }
    let total: isize = parts.iter().map(|p| p.1).sum();
    eprintln!(
        "reader 96: the reader frees {total} in all; its index database's page cache held {} B as redb counts it; excess {} against {} without the reader",
        w.reader_index_cache, w.excess, wo.excess
    );
    for (what, bytes) in &parts[1..] {
        assert!(*bytes > 0, "reader 96: {what} frees {bytes}");
    }
    let (dropped, unnamed) = w
        .reader_dropped
        .clone()
        .expect("the reader's drop freed allocations of its landings");
    for (owner, bytes, n) in &dropped {
        eprintln!("reader 96: the drop freed from landings 1 to 5: {owner}: {bytes} B in {n}");
    }
    let mut by: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (size, bt) in &unnamed {
        let e = by.entry(first_frame(bt)).or_default();
        e.0 += size;
        e.1 += 1;
    }
    for (frame, (bytes, n)) in by {
        eprintln!(
            "reader 96: the drop freed from landings 1 to 5, no named owner: {bytes} B in {n}, innermost at {frame}"
        );
    }
    assert!(
        w.reader_index_cache > 0
            && dropped
                .iter()
                .any(|(o, b, _)| *o == "index database (redb)" && *b > 0),
        "reader 96: the drop freed no page of the old index database: {dropped:?}"
    );
    for r in [w, wo] {
        assert_eq!(
            r.parts("old reader").iter().map(|p| p.1).sum::<isize>() != 0,
            std::ptr::eq(r, w),
            "only the run with the reader releases one"
        );
    }
    let (wn, wu) = w
        .survivors
        .clone()
        .expect("the reader's landings were tracked");
    let (won, wou) = wo
        .survivors
        .clone()
        .expect("the same landings were tracked");
    eprintln!("reader 96: landings 1 to 5 leave live, with the reader: {wn:?}");
    eprintln!("reader 96: landings 1 to 5 leave live, without it: {won:?}");
    assert!(
        wu.is_empty() && wou.is_empty(),
        "reader 96: {} and {} allocations with no named owner",
        wu.len(),
        wou.len()
    );
    assert_eq!(
        wn, won,
        "reader 96: what landings 1 to 5 leave live, with the reader and without it"
    );
}

/// The census reads an allocation's owner off the backtrace its platform prints: full paths
/// (Linux, and the gate's symbols with no line tables), or bare names with their source files
/// (macOS's debug line tables, [`Frame`]).
/// - Recorded for real here: opening a project and writing to it leaves live allocations of the
///   index database's (redb) and of the brief registry's, and each is read as its owner's.
/// - The same allocation printed both ways has the same owner, past the recorder's frames.
/// - A frame of rdy's code that no owner names is no owner's, a bare frame of a function written
///   in an owner's file for another type is not the owner's, and the test's own frames name
///   nothing once a frame of rdy's code is inside them.
#[test]
fn r6913_owner_of_reads_native_backtraces() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    live_alloc::sites::open();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    write(&mut r, "work", doc_ops(0, 2));
    live_alloc::sites::close();
    let (named, unnamed) = live_alloc::sites::take(attribute).unwrap();
    let (owners, unnamed_n) = (named.clone(), unnamed.len());
    live_alloc::sites::drop_uncounted((named, unnamed));
    eprintln!("init and one write leave live: {owners:?}, and {unnamed_n} of no named owner");
    for owner in ["index database (redb)", "brief registry"] {
        assert!(
            owners
                .iter()
                .any(|(o, b, n)| *o == owner && *b > 0 && *n > 0),
            "no live allocation read as {owner:?}: {owners:?}"
        );
    }
    drop(r);

    let recorder_linux = "   0: std::backtrace::Backtrace::create
   1: scope_share_alloc::live_alloc::sites::born
   2: <scope_share_alloc::live_alloc::Live as core::alloc::global::GlobalAlloc>::alloc
   3: __rust_alloc
   4: alloc::raw_vec::RawVecInner<A>::finish_grow
";
    let recorder_mac = "   0: <std::backtrace::Backtrace>::create
             at /rustc/0/library/std/src/backtrace.rs:331:13
   1: {closure#0}
             at ./tests/scope_share_alloc.rs:126:26
   2: guarded<scope_share_alloc::live_alloc::sites::born::{closure_env#0}>
             at ./tests/scope_share_alloc.rs:116:17
   3: born
             at ./tests/scope_share_alloc.rs:125:13
   4: alloc
             at ./tests/scope_share_alloc.rs:44:13
   5: __rust_alloc
             at ./tests/scope_share_alloc.rs:262:15
   6: <alloc::raw_vec::RawVecInner>::finish_grow
   7: grow_one<redb::tree_store::page_store::bitmap::U64GroupedBitmap, alloc::alloc::Global>
             at /h/.rustup/toolchains/x/lib/rustlib/src/rust/library/alloc/src/raw_vec/mod.rs:188:29
";
    let cases: &[(&str, &str, &str, Option<&str>)] = &[
        (
            "the index database's",
            "   5: redb::tree_store::page_store::cached_file::PagedCachedFile::flush_write_buffer
   6: redb::db::Database::new
   7: rdy_store::index::Index::open_checked_or_outdated
",
            "   8: flush_write_buffer
             at /h/.cargo/registry/src/index.crates.io-1/redb-4.3.0/src/tree_store/page_store/cached_file.rs:310:9
   9: new
             at /h/.cargo/registry/src/index.crates.io-1/redb-4.3.0/src/db.rs:1100:20
  10: open_checked_or_outdated
             at /w/src/rdy/crates/rdy-store/src/index.rs:1876:30
",
            Some("index database (redb)"),
        ),
        (
            "an included set",
            "   5: hashbrown::raw::RawTable<T>::reserve_rehash
   6: rdy_store::store::IncludedSets::put
   7: <rdy_store::store::StoreReader>::cache_set
   8: <rdy_store::store::StoreReader>::set_at
",
            "   8: reserve_rehash<(alloc::string::String, rdy_store::store::CachedSet)>
             at /h/.cargo/registry/src/index.crates.io-1/hashbrown-0.15.0/src/raw/mod.rs:900:5
   9: put
             at /w/crates/rdy-store/src/store.rs:530:9
  10: cache_set
             at /w/crates/rdy-store/src/store.rs:4910:9
  11: set_at
             at /w/crates/rdy-store/src/view.rs:580:13
",
            Some("store's included sets by view name"),
        ),
        (
            "a brief record",
            "   5: <rdy_engine::brief::BriefRegistry>::record
   6: <rdy_engine::handle::Rdy>::write_briefed
",
            "   8: record
             at ./src/brief.rs:600:9
   9: write_briefed
             at ./src/handle.rs:900:9
",
            Some("brief registry"),
        ),
        (
            "a briefing's read",
            "   5: <rdy_engine::read_state::ReadState>::brief
   6: <rdy_engine::handle::Rdy>::brief
",
            "   8: brief
             at ./src/brief.rs:1600:9
   9: brief
             at ./src/handle.rs:700:9
",
            None,
        ),
        (
            "a closure of a briefing's read",
            "   5: <rdy_engine::read_state::ReadState>::brief::{{closure}}
   6: core::iter::adapters::map::map_fold
   7: <rdy_engine::read_state::ReadState>::brief
",
            "   8: {closure#2}
             at ./src/brief.rs:1620:30
   9: map_fold
             at /rustc/0/library/core/src/iter/adapters/map.rs:88:21
  10: brief
             at ./src/brief.rs:1600:9
",
            None,
        ),
        (
            "the engine's state",
            "   5: <rdy_engine::read_state::ReadState>::materialized
   6: scope_share_alloc::Census::land_one
",
            "   8: materialized
             at /w/crates/rdy-engine/src/read_state.rs:400:9
   9: land_one
             at ./tests/scope_share_alloc.rs:840:9
",
            None,
        ),
        (
            "the test's own names",
            "   5: <alloc::string::String as core::clone::Clone>::clone
   6: scope_share_alloc::Census::land_one
",
            "   8: clone
             at /rustc/0/library/alloc/src/string.rs:2100:9
   9: land_one
             at ./tests/scope_share_alloc.rs:840:9
",
            Some("the test's own names"),
        ),
    ];
    for (what, linux, mac, owner) in cases {
        let linux = format!("{recorder_linux}{linux}");
        let mac = format!("{recorder_mac}{mac}");
        assert_eq!(owner_of(&linux), *owner, "{what}, printed with full paths");
        assert_eq!(owner_of(&mac), *owner, "{what}, printed with bare names");
    }
    assert_eq!(
        first_frame(&format!(
            "{recorder_mac}   8: flush\n             at /h/redb-4.3.0/src/db.rs:1:1\n"
        )),
        "redb::db::flush"
    );
    // Windows nightly: the Vec<Hash> grow uses a raw v0 symbol and the store
    // frames have no source lines. The surviving buffer belongs to last_batch.
    let windows = format!(
        "{recorder_linux}   8: RNvXs_NtNtCs89r4j2vouvF_5alloc3vec11spec_extendINtB6_3VecThNtNtCsi8QCe405YKw_9rdy_model4hash4HashEE\n   9: <rdy_store::store::Store>::acknowledge\n  10: <rdy_store::store::Store>::set_tracking\n  11: <rdy_store::store::Store>::open_batch\n  12: <rdy_store::store::Store>::write\n  13: <rdy_store::store::Store>::view_append\n  14: <rdy_engine::Rdy>::view_close\n"
    );
    assert_eq!(owner_of(&windows), Some("store's last batch (its frames)"));
}

/// r7001: the engine control of the daemon's memory census. It runs the soak's logical changes
/// and reads on one handle, with no CLI, no daemon and a small seed. Counts and bytes only. The
/// daemon's differences from it are the reply's own coverage reads, the status reads, the site
/// worker, the build features, the allocator and the fixture's scale.
/// r7002: a reader held across both releases of carried coverage (a label worked out again,
/// a view emptied by its landing) keeps its own results and its first error. Its old memo
/// entries live only through it: the published state holds no edge to them, so dropping the
/// reader frees them, at least the bytes the census charged to it alone.
#[test]
fn r7002_last_reader_owns_evicted_coverage_inputs() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    write(&mut r, "work", doc_ops(0, 6));
    let (first, _) = land(&mut r, "work");
    write(&mut r, "work", doc_ops(1, 6));
    land(&mut r, "work");
    write(&mut r, "side", doc_ops(2, 6));
    let (canon, side) = (Scope::Canon, Scope::View("side".into()));
    let past = r.read().resolve_scope(&first).unwrap();

    let old = r.read();
    let (canon_old, side_old) = (
        old.coverage_issues(&canon).unwrap(),
        old.coverage_issues(&side).unwrap(),
    );
    let error = old.coverage_issues(&past).unwrap_err();
    let entry = |label: &str| {
        let mut held = old.coverage_entries_for_tests(label);
        assert_eq!(held.len(), 1, "{label}: one entry");
        held.remove(0)
    };
    let (canon_entry, side_entry) = (entry("canon"), entry("view/side"));

    // the view lands (it is emptied), then canon is read again
    land(&mut r, "side");
    let st = r.read();
    assert!(st.included("side").is_empty());
    st.coverage_issues(&canon).unwrap();
    let (current, previous) = st.coverage_labels_for_tests();
    assert!(
        !previous
            .iter()
            .any(|l| current.contains(l) || l == "view/side"),
        "{current:?} {previous:?}"
    );
    drop(st);

    // the held reader's results and first error are its own
    assert!(std::sync::Arc::ptr_eq(
        &old.coverage_issues(&canon).unwrap(),
        &canon_old
    ));
    assert!(std::sync::Arc::ptr_eq(
        &old.coverage_issues(&side).unwrap(),
        &side_old
    ));
    let again = old.coverage_issues(&past).unwrap_err();
    assert_eq!((again.code, &again.message), (error.code, &error.message));
    for (label, e) in [("canon", &canon_entry), ("view/side", &side_entry)] {
        assert_eq!(
            e.strong_count(),
            1,
            "{label}: the held reader alone owns it"
        );
    }

    #[cfg(feature = "qa-memory-census")]
    let charged = {
        let c = r.memory_census(std::slice::from_ref(&old), &|| None);
        let e = c.coverage_edges;
        assert_eq!((e.superseded_labels, e.inactive_labels), (0, 0), "{e:?}");
        assert_eq!(e.both_freed_bytes, 0, "{e:?}");
        let row = c
            .owners
            .iter()
            .find(|o| o.owner == "held_readers")
            .expect("a held readers row")
            .clone();
        assert!(row.exclusive_bytes > 0, "{row:?}");
        row.exclusive_bytes - row.modelled_bytes
    };
    let freed = freed_by(|| drop((canon_old, side_old, old)));
    assert!(canon_entry.upgrade().is_none() && side_entry.upgrade().is_none());
    eprintln!("r7002: dropping the held reader freed {freed}");
    assert!(freed > 0);
    #[cfg(feature = "qa-memory-census")]
    assert!(freed as u64 >= charged, "freed {freed}, charged {charged}");
}

#[cfg(feature = "qa-memory-census")]
mod r7001 {
    use super::*;
    use rdy_engine::tensions::set::CacheOwner;
    use rdy_engine::tensions::set::census::{self, MemoryCensus};
    use std::sync::Arc;

    /// The seed: 2 folders of 2 docs of 6 claims.
    const SEED: (usize, usize, usize) = (2, 2, 6);
    /// The views the soak keeps pending.
    const PENDING: usize = 4;

    /// The checkpoints, in landings: 400 only in a deep run.
    fn checkpoints() -> Vec<usize> {
        let mut at = vec![5, 40];
        if std::env::var("RDY_QA_DEEP").is_ok_and(|v| v == "1") {
            at.push(400);
        }
        at
    }

    /// The soak's project on one handle: `open` holds the pending (view, proposal id).
    struct Soak {
        _dir: tempfile::TempDir,
        r: Rdy,
        open: Vec<(String, String)>,
        /// The first landing of the sequence.
        first: Option<String>,
        cycles: usize,
        landed: usize,
        seed_blocks: usize,
    }

    impl Soak {
        fn new() -> Soak {
            let dir = tempfile::tempdir().unwrap();
            rdy_engine::testkit::generate_tree(dir.path(), SEED.0, SEED.1, SEED.2);
            let mut r = Rdy::open(dir.path()).unwrap();
            let seed = propose_answered(&mut r, "work");
            r.land(&approver(), seed.trim_start_matches("proposal:"))
                .unwrap();
            let seed_blocks = r.read().materialized(&Scope::Canon).unwrap().len();
            let s = Soak {
                _dir: dir,
                r,
                open: vec![],
                first: None,
                cycles: 0,
                landed: 0,
                seed_blocks,
            };
            s.r.read().suspect_details(&Scope::Canon).unwrap();
            s.status();
            s
        }

        /// What `rdy status` reads before its memory report.
        fn status(&self) {
            let st = self.r.read();
            st.version_position(&Scope::Canon).unwrap();
            for (name, _) in st.views_with_changes() {
                st.version_position(&Scope::View(name)).unwrap();
            }
            st.suspect_details(&Scope::Canon).unwrap();
            st.coverage_summary(&Scope::Canon).unwrap();
        }

        /// One soak cycle: a new doc and its proposal, the oldest pending landed past four,
        /// then the three older pending views and their versions read, then the status reads.
        fn cycle(&mut self) {
            self.cycles += 1;
            let view = format!("soak-{}", self.cycles);
            self.r
                .new_doc(&writer(), &view, &view, None, Some(&view))
                .unwrap();
            self.r
                .read()
                .coverage_summary(&Scope::View(view.clone()))
                .unwrap();
            let p = self
                .r
                .propose(&writer(), &view, &view, Some(SUMMARY))
                .unwrap();
            self.open.push((view, p.id));
            if self.open.len() > PENDING {
                let (_, oldest) = self.open.remove(0);
                let landing = self.r.land(&approver(), &oldest).unwrap();
                self.first.get_or_insert(landing);
                self.landed += 1;
            }
            let st = self.r.read();
            for (view, id) in &self.open[..self.open.len() - 1] {
                st.suspect_details(&Scope::View(view.clone())).unwrap();
                st.view_plan(view).unwrap();
                st.diff_reply(
                    &DiffRequest {
                        from: "canon".into(),
                        to: Some(format!("proposal:{id}")),
                        ..DiffRequest::default()
                    },
                    None,
                )
                .unwrap();
            }
            drop(st);
            self.status();
        }

        fn to(&mut self, landings: usize) {
            while self.landed < landings {
                self.cycle();
            }
        }

        fn census(&self) -> MemoryCensus {
            self.r.memory_census(&[], &|| None)
        }
    }

    fn row<'c>(c: &'c MemoryCensus, owner: &str) -> &'c census::OwnerRow {
        c.owners
            .iter()
            .find(|r| r.owner == owner)
            .unwrap_or_else(|| panic!("no owner row {owner:?}: {:?}", names(c)))
    }

    fn names(c: &MemoryCensus) -> Vec<&str> {
        c.owners.iter().map(|r| r.owner.as_str()).collect()
    }

    /// `walked` is the bytes the census counts for a structure the allocator measured as
    /// `allocated`. Its measured bytes (all but the estimates), the only ones a proof may
    /// subtract, never pass the allocation; measured and estimated together reach at least nine
    /// tenths of it.
    fn reconciles(what: &str, walked: census::Walked, allocated: isize) {
        let allocated = allocated as u64;
        eprintln!(
            "{what}: walked {} ({} modelled), allocated {allocated}",
            walked.bytes, walked.modelled
        );
        assert!(allocated > 0, "{what}: nothing allocated");
        let measured = walked.bytes - walked.modelled;
        assert!(
            measured <= allocated,
            "{what}: the census measures {measured} of {allocated} allocated",
        );
        assert!(
            walked.bytes * 10 >= allocated * 9,
            "{what}: the census counts only {} of {allocated} allocated",
            walked.bytes
        );
    }

    /// r7001: the required-state counter is canon's own content, built indexes and open refs,
    /// as they stand: exact count deltas for five blocks added, an equal-size replacement, the
    /// removal of the five and an explicit close; what a held reader alone keeps is its own
    /// row's, never the counter's. Its bytes reconcile with an independently allocated copy of
    /// canon's blocks, graph and lexicon.
    #[test]
    fn r7001_required_state_follows_current_content_and_refs() {
        let _serial = serial();
        let mut s = Soak::new();
        let c0 = s.census();
        assert_eq!(c0.counts.canon_blocks, s.seed_blocks);
        let sum = |c: &MemoryCensus| {
            let r = &c.required_state_bytes;
            assert_eq!(
                r.total,
                r.canon_content_bytes + r.canon_derived_bytes + r.current_ref_bytes
            );
            // the estimates are given apart, by the same three components, and are no part of
            // the counter
            let json = serde_json::to_value(c).unwrap();
            let estimated = &json["required_state_bytes"]["estimated"];
            let of = |key: &str| {
                estimated[key]
                    .as_u64()
                    .unwrap_or_else(|| panic!("{key}: {json}"))
            };
            assert!(of("total") > 0, "{estimated}");
            assert_eq!(
                of("total"),
                of("canon_content_bytes") + of("canon_derived_bytes") + of("current_ref_bytes")
            );
            for edge in ["superseded", "inactive", "both"] {
                let edges = &json["coverage_edges"];
                assert!(edges[format!("{edge}_freed_bytes")].is_u64(), "{edges}");
                assert!(edges[format!("{edge}_estimated_bytes")].is_u64(), "{edges}");
            }
            // an owner that counts itself is not walked: its count is never given as bytes it
            // holds alone
            let index = json["owners"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["owner"] == "index_page_cache")
                .expect("the index cache's row");
            assert_eq!(index["inclusive_bytes"], 0, "{index}");
            assert_eq!(index["exclusive_bytes"], 0, "{index}");
            assert_eq!(
                index["unreconciled_bytes"], json["counts"]["index_cache_bytes"],
                "{index}"
            );
            assert!(r.canon_content_bytes > 0 && r.canon_derived_bytes > 0);
            assert!(r.current_ref_bytes > 0);
        };
        sum(&c0);

        // five blocks added: one doc and its four sections
        let added =
            s.r.new_doc(&writer(), "add", "add", None, Some("add"))
                .unwrap();
        land(&mut s.r, "add");
        s.status();
        let c1 = s.census();
        sum(&c1);
        assert_eq!(c1.counts.canon_blocks, s.seed_blocks + 5);
        assert_eq!(c1.counts.open_empty_views, c0.counts.open_empty_views + 1);
        assert_eq!(c1.counts.closed_views, 0);
        assert!(
            c1.required_state_bytes.canon_content_bytes
                > c0.required_state_bytes.canon_content_bytes
        );
        assert!(
            c1.required_state_bytes.current_ref_bytes > c0.required_state_bytes.current_ref_bytes
        );

        // an equal-size replacement, twice: the second and third states hold the same bytes
        let m = s.r.read().materialized(&Scope::Canon).unwrap();
        let claim = m
            .iter()
            .find(|b| b.block_type == "claim")
            .expect("a seeded claim")
            .id
            .to_string();
        drop(m);
        let mut replaced = vec![];
        for text in ["alpha alpha alpha", "omega omega omega"] {
            write(
                &mut s.r,
                "swap",
                json!([{"op": "update", "id": claim, "body": text}]),
            );
            land(&mut s.r, "swap");
            s.status();
            replaced.push(s.census());
        }
        let [a, b] = &replaced[..] else {
            panic!("two replacements")
        };
        assert_eq!(a.counts.canon_blocks, c1.counts.canon_blocks);
        assert_eq!(b.counts.canon_blocks, c1.counts.canon_blocks);
        assert_eq!(
            a.required_state_bytes.canon_content_bytes,
            b.required_state_bytes.canon_content_bytes
        );

        // the five removed, while a reader holds the state with them
        let old = s.r.read();
        old.materialized(&Scope::Canon).unwrap();
        let mut ids: Vec<String> = added.created.values().cloned().collect();
        ids.sort_by_key(|id| {
            let m = old.materialized(&Scope::View("add".into())).unwrap();
            m.get(&BlockId::parse(id).unwrap())
                .is_none_or(|b| b.parent.is_none())
        });
        assert_eq!(ids.len(), 5, "{ids:?}");
        let ops: Vec<Value> = ids
            .iter()
            .map(|id| json!({"op": "delete", "id": id}))
            .collect();
        write(&mut s.r, "remove", json!(ops));
        land(&mut s.r, "remove");
        s.status();
        let held = s.r.memory_census(std::slice::from_ref(&old), &|| None);
        let alone = s.census();
        assert_eq!(held.counts.canon_blocks, s.seed_blocks);
        assert_eq!(held.counts.held_readers, 1);
        assert!(
            held.required_state_bytes.canon_content_bytes
                < b.required_state_bytes.canon_content_bytes
        );
        assert_eq!(
            held.required_state_bytes, alone.required_state_bytes,
            "a held reader moves nothing into the counter"
        );
        let readers = row(&held, "held_readers");
        assert!(readers.exclusive_bytes > 0, "{readers:?}");
        assert_eq!(row(&alone, "held_readers").inclusive_bytes, 0);
        drop(old);

        // an explicit close takes the view out of the open refs
        let before = s.census();
        s.r.view_close(&writer(), &["add".to_string()], "").unwrap();
        s.status();
        let after = s.census();
        assert_eq!(after.counts.closed_views, before.counts.closed_views + 1);
        assert_eq!(
            after.counts.open_empty_views + 1,
            before.counts.open_empty_views
        );
        assert!(
            after.required_state_bytes.current_ref_bytes
                < before.required_state_bytes.current_ref_bytes
        );
        assert!(after.closed_ref_bytes > before.closed_ref_bytes);

        // an independently allocated copy of canon, measured by the allocator
        let st = s.r.read();
        let m = st.materialized(&Scope::Canon).unwrap();
        let tracking = st.pack().tracking();
        let source: Vec<Block> = m.iter().cloned().collect();
        let snapshot = || StateSnapshot {
            blocks: source
                .iter()
                .map(|b| (b.id.clone(), b.version_hash()))
                .collect(),
        };
        let mut copy = None;
        let bytes = live_alloc::kept_here_by(|| {
            copy = Some(Materialized::build(
                snapshot(),
                source.iter().map(|b| (b.id.clone(), b.clone())).collect(),
            ));
        });
        let copy = copy.unwrap();
        reconciles("content", census::measure(|v| copy.census(v)), bytes);
        let mut graph = None;
        let bytes = live_alloc::kept_here_by(|| {
            graph = Some(rdy_graph::Graph::build_with(
                source.iter(),
                Arc::new(tracking.clone()),
            ));
        });
        let graph = graph.unwrap();
        reconciles("graph", census::measure(|v| graph.census(v)), bytes);
        let mut lexicon = None;
        let bytes = live_alloc::kept_here_by(|| {
            lexicon = Some(rdy_engine::lexicon::Lexicon::build(
                st.pack(),
                source.iter(),
            ));
        });
        let lexicon = lexicon.unwrap();
        reconciles("lexicon", census::measure(|v| lexicon.census(v)), bytes);
    }

    /// r7001: the soak's changes and reads on one handle, uninterrupted: at each checkpoint the
    /// counts follow the landings, and no owner was cleared, released or reindexed on the way.
    #[test]
    fn r7001_continuous_census_keeps_owners_until_the_endpoint() {
        let _serial = serial();
        let mut s = Soak::new();
        let mut seen: Vec<MemoryCensus> = vec![];
        for at in checkpoints() {
            s.to(at);
            let c = s.census();
            let n = &c.counts;
            assert_eq!(n.canon_blocks, s.seed_blocks + 5 * at, "{at}");
            assert_eq!(n.pending_proposals, PENDING, "{at}");
            assert_eq!(n.open_views, at + 5, "{at}");
            assert_eq!(n.open_active_views, PENDING, "{at}");
            assert_eq!(n.open_empty_views, at + 1, "{at}");
            assert_eq!(n.closed_views, 0, "{at}");
            assert!(n.proposal_lru <= 4 && n.landing_lru <= 4, "{at}: {n:?}");
            assert!(
                n.coverage_previous <= 8 && n.coverage_current <= 8,
                "{at}: {n:?}"
            );
            assert_eq!(n.clear_calls, 0, "{at}: a cache was cleared");
            // the newest pending version is the one no read asks for
            let newest = &s.open[PENDING - 1].1;
            assert!(
                !c.proposal_lru.iter().any(|p| p == newest),
                "{at}: {newest} in {:?}",
                c.proposal_lru
            );
            for (_, older) in &s.open[..PENDING - 1] {
                assert!(
                    c.proposal_lru.iter().any(|p| p == older),
                    "{at}: {older} not in {:?}",
                    c.proposal_lru
                );
            }
            if let Some(prev) = seen.last() {
                let steps = at - prev.counts.open_views + 5;
                assert_eq!(n.plan_heads, prev.counts.plan_heads + steps, "{at}");
                assert!(n.brief_records >= prev.counts.brief_records + steps, "{at}");
                assert!(n.brief_records <= rdy_engine::brief::BRIEF_REGISTRY_CAP);
                assert!(c.required_state_bytes.total > prev.required_state_bytes.total);
            }
            for o in &c.owners {
                assert!(
                    o.exclusive_bytes + o.shared_bytes == o.inclusive_bytes,
                    "{at}: {o:?}"
                );
            }
            eprintln!(
                "engine census at {at}: {}",
                serde_json::to_string(&c).unwrap()
            );
            seen.push(c);
        }
    }

    /// The release steps, each with the owner rows it alone frees.
    const STEPS: [(CacheOwner, &[&str]); 7] = [
        (CacheOwner::AsOf, &["proposal_cache", "landing_cache"]),
        (CacheOwner::Memo, &["read_memos"]),
        (CacheOwner::Vpos, &["version_positions"]),
        (CacheOwner::ProposalTouched, &["proposal_touched"]),
        (CacheOwner::Coverage, &["coverage_current"]),
        (CacheOwner::CoverageCarried, &["coverage_previous"]),
        (CacheOwner::CanonSteps, &["canon_steps"]),
    ];

    /// r7001: a run that ends at its checkpoint releases each owner in turn: each release gives
    /// the allocator back at least the bytes the census charged to that owner alone, and once
    /// every owner is released and the index rebuilt, every allocation the run made that still
    /// lives has a named owner.
    #[test]
    fn r7001_terminal_release_reconciles_unique_owners() {
        let _serial = serial();
        for at in checkpoints() {
            let mut s = Soak::new();
            // where each allocation of the last four landings was made; a census first, so that
            // no lock is first made inside the window
            s.to(at - 4);
            s.census();
            live_alloc::sites::open();
            s.to(at);
            live_alloc::sites::close();
            let c = s.census();
            let st = s.r.read();
            for (owner, rows) in STEPS {
                let charged: u64 = rows.iter().map(|r| row(&c, r).exclusive_bytes).sum();
                let modelled: u64 = rows.iter().map(|r| row(&c, r).modelled_bytes).sum();
                let freed = freed_by(|| st.release_cache_for_tests(owner));
                let measured = charged - modelled;
                eprintln!(
                    "{at}: {owner:?} freed {freed}, measured {measured}, {modelled} estimated"
                );
                assert!(
                    freed >= 0 && freed as u64 >= measured,
                    "{at}: {owner:?} freed {freed} of the {measured} bytes measured for {rows:?}"
                );
            }
            st.release_cache_for_tests(CacheOwner::Drift);
            st.release_cache_for_tests(CacheOwner::StoreMaps);
            drop(st);
            drop(s.r.take_logged_for_tests());
            s.r.republish_for_tests().unwrap();
            s.r.reindex().unwrap();
            // the proposal ids are the test's own
            drop(std::mem::take(&mut s.open));
            let (named, unnamed) = live_alloc::sites::take(attribute).unwrap();
            let (owners, mut frames) = (
                named.clone(),
                unnamed
                    .iter()
                    .map(|(size, bt)| (first_frame(bt), *size))
                    .collect::<Vec<_>>(),
            );
            frames.sort();
            let report = frames.clone();
            live_alloc::sites::drop_uncounted((named, unnamed, frames));
            eprintln!("{at}: still live: {owners:?}");
            assert!(
                report.is_empty(),
                "{at}: allocations with no named owner: {report:?}"
            );
        }
    }

    /// r7001: a reader held from the first checkpoint owns what only it keeps; the counter of
    /// the current state is the same with it and without it, and dropping it gives back at least
    /// what the census charged to it.
    #[test]
    fn r7001_held_reader_release_reconciles_at_the_same_checkpoint() {
        let _serial = serial();
        let at = checkpoints();
        let (from, to) = (at[0], at[at.len() - 1]);
        let mut s = Soak::new();
        s.to(from);
        let old = s.r.read();
        old.materialized(&Scope::Canon).unwrap();
        s.to(to);
        let with = s.r.memory_census(std::slice::from_ref(&old), &|| None);
        let without = s.census();
        assert_eq!(with.required_state_bytes, without.required_state_bytes);
        let r = row(&with, "held_readers").clone();
        assert!(r.exclusive_bytes > 0, "{r:?}");
        let gone = Arc::downgrade(&old);
        let freed = freed_by(|| drop(old));
        assert!(gone.upgrade().is_none(), "nothing else holds the reader");
        eprintln!(
            "reader from {from} at {to}: freed {freed}, charged {} ({} modelled)",
            r.exclusive_bytes, r.modelled_bytes
        );
        assert!(freed as u64 >= r.exclusive_bytes - r.modelled_bytes);
        let after = s.census();
        assert_eq!(after.required_state_bytes, without.required_state_bytes);
        assert_eq!(row(&after, "held_readers").inclusive_bytes, 0);
    }

    /// r7001: every byte the census calls measured lies in an allocation of its own: no
    /// allocation is claimed for more than the allocator gave it, over every owner of a project
    /// with landings, pending views and held caches. The required-state counter is the sum of
    /// such units and no other, and so is the capped caches' reconciled figure, with no unit
    /// in both: a proof subtracts nothing the allocator does not hold, and nothing twice. What
    /// the caches count for themselves is all in one of the two cache figures.
    #[test]
    fn r7001_every_measured_byte_lies_in_its_own_allocation() {
        let _serial = serial();
        live_alloc::sites::open_plain();
        let mut s = Soak::new();
        s.to(12);
        // an old landing read, so that the capped maps and the landing cache hold something
        let first = s.first.clone().expect("a landing");
        let old = Scope::At(first.parse().expect("a landing hash"));
        s.r.read().materialized(&old).unwrap();
        drop((first, old));
        let (c, units) = s.r.memory_census_units();
        live_alloc::sites::close();
        let report = live_alloc::sites::spans(|mut spans| {
            spans.sort_unstable();
            let mut claimed: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
            let mut outside = vec![];
            for u in &units {
                let after = spans.partition_point(|(at, _)| *at <= u.at);
                match after.checked_sub(1).map(|i| spans[i]) {
                    Some((base, size)) if u.at < base + size => {
                        claimed.entry(base).or_insert((size, 0)).1 += u.bytes;
                    }
                    _ => outside.push((u.at, u.bytes)),
                }
            }
            let over: Vec<(usize, usize)> = claimed
                .values()
                .filter(|(size, claim)| claim > size)
                .copied()
                .collect();
            (
                outside.len(),
                outside.into_iter().take(8).collect::<Vec<_>>(),
                over,
            )
        })
        .unwrap();
        let (outside, first, over) = &report;
        assert_eq!(*outside, 0, "measured units in no allocation: {first:?}");
        assert!(
            over.is_empty(),
            "allocations claimed past their size (size, claimed): {over:?}"
        );
        let required: u64 = units
            .iter()
            .filter(|u| u.required)
            .map(|u| u.bytes as u64)
            .sum();
        assert!(units.len() > 1000, "{} units", units.len());
        assert_eq!(c.required_state_bytes.total, required);
        let capped: u64 = units
            .iter()
            .filter(|u| u.capped)
            .map(|u| u.bytes as u64)
            .sum();
        assert!(capped > 0, "the map cache holds a map");
        assert_eq!(c.capped_caches.reconciled_bytes, capped);
        assert!(!units.iter().any(|u| u.required && u.capped));
        assert!(c.counts.index_cache_bytes > 0);
        let own = (c.counts.store_map_bytes + c.counts.index_cache_bytes) as u64;
        assert!(
            c.capped_caches.unreconciled_bytes >= c.counts.index_cache_bytes as u64
                && c.capped_caches.reconciled_bytes + c.capped_caches.unreconciled_bytes >= own,
            "{:?} of {own}",
            c.capped_caches
        );
        live_alloc::sites::drop_uncounted(report);
    }

    /// r7001: the brief registry's and the version steps' bytes reconcile with the allocator,
    /// over records of varied sizes and counts at the tables' and trees' capacity boundaries.
    #[test]
    fn r7001_brief_and_step_bytes_reconcile_with_allocation() {
        use rdy_engine::brief::{BRIEF_REGISTRY_CAP, BriefRecord, BriefRegistry, Governance};
        let _serial = serial();
        let id = |n: usize| BlockId::parse(&format!("c-{:05X}", n + 0x10000)).unwrap();
        let record = |n: usize, blocks: usize| {
            let covers = (0..blocks).map(|i| id(n * 1000 + i)).collect();
            let recorded = (0..blocks)
                .map(|i| (id(n * 1000 + i), Some(Hash::of(&i.to_le_bytes()))))
                .collect();
            BriefRecord {
                token: Hash::of(format!("record {n} {blocks}").as_bytes()),
                covers,
                recorded,
                governance: Governance::default(),
            }
        };
        for (records, blocks) in [
            (1, 1),
            (3, 5),
            (4, 5),
            (7, 5),
            (8, 11),
            (14, 12),
            (15, 12),
            (28, 5),
            (29, 5),
            (100, 40),
        ] {
            let mut held = None;
            let bytes = live_alloc::kept_here_by(|| {
                let reg = BriefRegistry::new(BRIEF_REGISTRY_CAP);
                for n in 0..records {
                    reg.insert(Arc::new(record(n, blocks)));
                }
                held = Some(Box::new(reg));
            });
            let reg = held.unwrap();
            reconciles(
                &format!("registry of {records} records of {blocks} blocks"),
                census::measure(|v| reg.census(v)),
                bytes - std::mem::size_of::<BriefRegistry>() as isize,
            );
        }
        for n in [1usize, 3, 4, 7, 8, 14, 15, 28, 29, 1000] {
            let mut held = None;
            let bytes = live_alloc::kept_here_by(|| held = Some(census::steps_probe(n)));
            let (steps, walked) = held.unwrap();
            reconciles(&format!("{n} version steps"), walked, bytes);
            drop(steps);
        }
    }
}
