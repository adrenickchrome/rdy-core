//! The caches charge at least what they hold, by the bytes the allocator handed out:
//! - the map cache's charge for a kept map is within a small margin of it, whatever shape the
//!   map came in;
//! - the record cache of one stream open never charges a kept decoded value less than it holds.
//!
//! Its own binary: the global allocator below counts what each thread holds, so each test
//! measures only its own thread.
use rdy_model::{BlockId, Hash};
use rdy_store::snapshot::{BlockMap, CacheTag, MapCache};
use std::sync::Arc;

/// A global allocator that keeps the live bytes this thread holds.
mod live_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    pub struct Live;

    thread_local! {
        static LIVE: Cell<isize> = const { Cell::new(0) };
    }

    fn add(n: isize) {
        let _ = LIVE.try_with(|l| l.set(l.get().saturating_add(n)));
    }

    // SAFETY: every call goes to `System` with the caller's arguments unchanged.
    #[allow(unsafe_code)]
    unsafe impl GlobalAlloc for Live {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            add(layout.size() as isize);
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            add(layout.size() as isize);
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc_zeroed` requires.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            add(-(layout.size() as isize));
            // SAFETY: `ptr` came from `System` with `layout` (every allocation here is System's).
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            add(new_size as isize - layout.size() as isize);
            // SAFETY: `ptr` came from `System` with `layout`; the caller's new size.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    /// The bytes this thread holds now.
    pub fn live() -> isize {
        LIVE.with(Cell::get)
    }
}

#[global_allocator]
static ALLOC: live_alloc::Live = live_alloc::Live;

const DIGITS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// The `i`th id: prefix `c`, `cl` or `doc` by turn, and a 5-digit body.
fn id(i: usize) -> BlockId {
    let prefix = ["c", "cl", "doc"][i % 3];
    let body: String = (0..5)
        .map(|k| DIGITS[(i >> (5 * k)) & 31] as char)
        .collect();
    BlockId::parse(&format!("{prefix}-{body}")).unwrap()
}

/// A map of `n` entries, inserted one at a time in a scattered order (the worst node fill).
fn scattered(n: usize) -> BlockMap {
    let mut m = BlockMap::new();
    let step = 7919; // prime, so `i * step % n` visits every index when n is not its multiple
    for i in 0..n {
        let k = (i * step) % n;
        m.insert(id(k), Hash([k as u8; 32]));
    }
    m
}

/// A map of `n` entries, inserted in order.
fn sorted(n: usize) -> BlockMap {
    (0..n).map(|k| (id(k), Hash([k as u8; 32]))).collect()
}

/// What the cache charges for `map` and what the allocator counted for keeping it.
fn charged_and_held(map: BlockMap) -> (usize, usize) {
    let cache = MapCache::new();
    let tag = CacheTag {
        source: 1,
        epoch: 0,
    };
    let map = Arc::new(map);
    let before = live_alloc::live();
    cache.insert(tag, Hash([9; 32]), Arc::clone(&map));
    let held = (live_alloc::live() - before) as usize;
    (cache.stats().1, held)
}

#[test]
fn kc1_the_map_cache_charges_the_bytes_its_maps_hold() {
    for n in [1_000, 20_000, 100_000] {
        for (shape, map) in [("scattered", scattered(n)), ("sorted", sorted(n))] {
            assert_eq!(map.len(), n);
            let (charged, held) = charged_and_held(map);
            let off = charged.abs_diff(held) as f64 / held as f64;
            eprintln!("{n} {shape}: charged {charged} held {held}");
            assert!(
                off < 0.01,
                "{n} entries ({shape}): charged {charged} bytes, held {held} ({:.1}% off)",
                off * 100.0
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// r6903: the record cache of one open charges a kept value at least what it holds

use rdy_model::plan::{Plan, PlanAct, PlanAnswer};
use rdy_model::signature::Signature;
use rdy_model::{
    ActorRun, Answer, AnswerAct, Assurance, Block, Change, FieldValue, LandingRecord, Op,
    Provenance, Role, SnapshotDelta, Tag,
};
use rdy_store::decoded_record::DecodedRecord;
use rdy_store::kinds;
use rdy_store::stream_source::{OPEN_CACHE_BYTES, value_charge_for_tests};
use std::collections::BTreeMap;

fn prov() -> Provenance {
    Provenance {
        actor: "human:a".into(),
        run: Some("run-1".into()),
        role: Role::Writer,
        at_ms: 1,
    }
}

fn block_with(i: usize, fields: BTreeMap<String, FieldValue>) -> Block {
    Block {
        id: id(i),
        block_type: "table".into(),
        parent: Some(id(i + 1)),
        order: "V".into(),
        fields,
        body: format!("body {i}"),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

fn change_of(ops: Vec<Op>) -> Change {
    Change {
        view: "work".into(),
        ops,
        deps: vec![Hash([1; 32])],
        provenance: prov(),
        justification: None,
        message: "m".into(),
        links: Default::default(),
        read_identity: None,
    }
}

/// A change of one block whose one field is a list of `n` maps of one entry each: the shape
/// whose decoded value holds the most per byte of its record (a B-tree node per map).
fn singleton_maps(n: usize) -> Change {
    let one = FieldValue::Map(BTreeMap::from([("k".to_string(), FieldValue::Null)]));
    let fields = BTreeMap::from([("rows".to_string(), FieldValue::List(vec![one; n]))]);
    change_of(vec![Op::Create {
        block: block_with(0, fields),
    }])
}

/// A change of `n` ops, each one large inline (an op holds a whole block) and owning little.
fn many_ops(n: usize) -> Change {
    let ops = (0..n)
        .map(|i| match i % 3 {
            0 => Op::Delete {
                base: Hash([2; 32]),
                id: id(i),
            },
            1 => Op::Create {
                block: block_with(i, BTreeMap::new()),
            },
            _ => Op::Update {
                base: Hash([3; 32]),
                block: block_with(i, BTreeMap::new()),
            },
        })
        .collect();
    change_of(ops)
}

/// A change whose blocks hold maps of every size up to `n` entries, keys inserted in a
/// scattered order (the least full B-tree nodes inserts give), and lists grown by pushes (their
/// capacity past their length).
fn scattered_maps(n: usize) -> Change {
    let ops = (1..=n)
        .map(|len| {
            let mut fields = BTreeMap::new();
            for i in 0..len {
                let k = (i * 7919) % len;
                let mut list = Vec::new();
                for j in 0..(k % 5) {
                    list.push(FieldValue::Int(j as i64));
                }
                fields.insert(format!("f{k:05}"), FieldValue::List(list));
            }
            Op::Create {
                block: block_with(len, fields),
            }
        })
        .collect();
    change_of(ops)
}

fn landing(changes: usize) -> LandingRecord {
    LandingRecord {
        proposal: Hash([4; 32]),
        prev: Some(Hash([5; 32])),
        state: Hash([6; 32]),
        approved_by: prov(),
        changes: (0..changes).map(|i| Hash([i as u8; 32])).collect(),
        chosen: None,
        checks: vec![Hash([7; 32])],
        assurance: Assurance::Local,
        relayed_by: Some(ActorRun {
            actor: "agent:r".into(),
            run: None,
        }),
        relay_evidence: None,
        approved_version: None,
        rebased_from: vec![],
        evidence: None,
        assessment: None,
        policy: None,
        read_identity: None,
    }
}

fn plan(answers: usize) -> Plan {
    Plan {
        stable: None,
        prev: None,
        view: "work".into(),
        proposal: None,
        answers: (0..answers)
            .map(|i| PlanAnswer {
                item: Hash([i as u8; 32]),
                act: PlanAct::Done,
                reason: Some(format!("reason {i}")),
                subject: None,
                cause: Hash([3; 32]),
                by: prov(),
            })
            .collect(),
        heads: vec![],
        provenance: prov(),
        seal: None,
        read_identity: None,
    }
}

/// The bytes the allocator counts for building and keeping `f`'s value as the record cache
/// keeps it (shared), with what the cache charges for it.
fn held_and_charged(f: impl FnOnce() -> DecodedRecord) -> (usize, Option<usize>) {
    let before = live_alloc::live();
    let kept = Arc::new(f());
    let held = (live_alloc::live() - before) as usize;
    (held, value_charge_for_tests(&kept))
}

/// `value`'s frame of kind `kind`: its raw kind and payload.
fn frame<T: serde::Serialize + 'static>(kind: u8, value: &T) -> (u8, Vec<u8>) {
    rdy_store::codec::item(kind, value).unwrap()
}

/// The record cache of an open charges a kept decoded value at least the bytes the allocator
/// handed out to build and keep it, measured here by the allocator itself. The cases are the
/// shapes a charge by serialized form misses: small maps (each a whole B-tree node), elements
/// large inline (charged by their own type's size, not a reference's), maps of every size
/// with keys inserted out of order, and vectors with capacity past their length. A value held
/// over the cache's byte cap is charged over it, so the cache never keeps it. A record whose
/// kind has no bound is charged nothing and never kept.
#[test]
fn r6903_kept_values_are_charged_at_least_what_they_hold() {
    let frames: Vec<(&str, (u8, Vec<u8>))> = vec![
        (
            "15,000 singleton maps",
            frame(kinds::CHANGE, &singleton_maps(15_000)),
        ),
        ("3,000 large ops", frame(kinds::CHANGE, &many_ops(3_000))),
        (
            "maps of every size to 200",
            frame(kinds::CHANGE, &scattered_maps(200)),
        ),
        (
            "a landing of 20,000 changes",
            frame(kinds::LANDING, &landing(20_000)),
        ),
        (
            "a snapshot delta of 20,000 rows",
            frame(
                kinds::SNAPSHOT_DELTA,
                &SnapshotDelta {
                    landing: Hash([1; 32]),
                    base: Some(Hash([2; 32])),
                    full: Hash([3; 32]),
                    set: (0..20_000).map(|i| (id(i), Hash([i as u8; 32]))).collect(),
                    drop: (20_000..30_000).map(id).collect(),
                },
            ),
        ),
        ("a plan of 5,000 answers", frame(kinds::PLAN, &plan(5_000))),
        (
            "a signature",
            frame(
                kinds::SIGNATURE,
                &Signature {
                    subject: Hash([1; 32]),
                    namespace: "rdy-approval-v1".into(),
                    statement: vec![7; 10_000],
                    sig: vec![8; 300],
                    signed_by: prov(),
                },
            ),
        ),
        (
            "a tag",
            frame(
                kinds::TAG,
                &Tag {
                    name: "v1".into(),
                    landing: Hash([1; 32]),
                    message: Some("first".into()),
                    tagged_by: prov(),
                },
            ),
        ),
        (
            "an answer",
            frame(
                kinds::ANSWER,
                &Answer {
                    item: "tag:v1".into(),
                    act: AnswerAct::Tag,
                    option: Some("o1".into()),
                    label: Some("yes".into()),
                    options: (0..500).map(|i| format!("option {i}")).collect(),
                    card_hash: None,
                    targets: vec![Hash([1; 32]); 500],
                    person: prov(),
                    relayed_by: None,
                    relay_evidence: None,
                    evidence_kind: None,
                    note: Some("a note".into()),
                },
            ),
        ),
    ];
    let mut over_cap = 0;
    for (what, (raw, payload)) in frames {
        // decoded by the decoder the batch check runs; the frame stays held apart
        let (held, charged) =
            held_and_charged(|| DecodedRecord::decode_frame(raw, &payload).unwrap());
        let charged = charged.unwrap_or_else(|| panic!("{what}: the cache keeps no value"));
        eprintln!(
            "r6903 {what}: held {held}, charged {charged} ({:.2}x)",
            charged as f64 / held as f64
        );
        assert!(charged >= held, "{what}: charged {charged}, held {held}");
        if held > OPEN_CACHE_BYTES {
            over_cap += 1;
        }
    }
    // the singleton maps hold more than the cap from a record a hundredth its size
    assert!(over_cap >= 1, "no case held over the cap");

    // built in memory rather than decoded: maps filled out of order and lists past their length
    let (held, charged) = held_and_charged(|| DecodedRecord::Change(Box::new(scattered_maps(300))));
    let charged = charged.unwrap();
    eprintln!("r6903 built maps of every size to 300: held {held}, charged {charged}");
    assert!(charged >= held, "built: charged {charged}, held {held}");

    // a kind with no bound is never kept
    let block = DecodedRecord::Block(Box::new(block_with(1, BTreeMap::new())));
    assert_eq!(value_charge_for_tests(&block), None);
}
