//! QA only (`qa-memory-census`): what a structure's allocations take, for the memory census of a
//! serving daemon. A walker names every allocation by its address, so one that two structures
//! share is one allocation. A size is [`Sizing::Exact`] when it follows from the layout the
//! structure has in this build, and [`Sizing::Model`] when it is worked out from a layout that
//! cannot be read from outside: a branch node of a tree, a hash table's buckets. Nothing here
//! allocates per entry, copies, clears or changes what it reads.

use imbl::{OrdMap, OrdSet};
use rdy_model::{Block, BlockId, FieldValue};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::mem::size_of;
use std::sync::Arc;

/// How a unit's bytes were found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sizing {
    Exact,
    Model,
}

/// What takes the allocations a walk finds.
pub trait Visit {
    /// One allocation, named `at`, of `bytes` requested bytes. `false`: the walk under way has
    /// already seen it, so the caller skips what it holds.
    fn unit(&mut self, at: usize, bytes: usize, sizing: Sizing) -> bool;
}

/// The two counts before an `Arc`'s value.
pub const ARC: usize = 2 * size_of::<usize>();

/// The entries of one imbl tree node.
const NODE: usize = 16;
/// The children an imbl branch is assumed to hold on average.
const BRANCH_FILL: usize = 13;

/// A modelled node is named by an address inside the structure it belongs to, tagged so that it
/// is never the address of an allocation (every one of which is aligned to 8).
const BRANCH_TAG: usize = 1;
const INNER_TAG: usize = 2;
const TABLE_TAG: usize = 3;
const RING_TAG: usize = 4;

fn exact(v: &mut dyn Visit, at: usize, bytes: usize) -> bool {
    bytes == 0 || v.unit(at, bytes, Sizing::Exact)
}

/// A string's buffer, at its capacity.
pub fn string(v: &mut dyn Visit, s: &String) {
    exact(v, s.as_ptr() as usize, s.capacity());
}

/// An optional string's buffer.
pub fn opt_string(v: &mut dyn Visit, s: &Option<String>) {
    if let Some(s) = s {
        string(v, s);
    }
}

/// The buffer of a string whose capacity cannot be read (a block id): its length.
pub fn text(v: &mut dyn Visit, s: &str) {
    exact(v, s.as_ptr() as usize, s.len());
}

/// A vector's buffer, at its capacity. `false`: already seen, with its elements.
pub fn vec_room<T>(v: &mut dyn Visit, list: &Vec<T>) -> bool {
    exact(v, list.as_ptr() as usize, list.capacity() * size_of::<T>())
}

/// An `Arc`'s allocation. `false`: already seen, with what the value holds.
pub fn arc<T>(v: &mut dyn Visit, a: &Arc<T>) -> bool {
    let bytes = (ARC + size_of::<T>()).next_multiple_of(std::mem::align_of::<T>().max(8));
    v.unit(Arc::as_ptr(a) as usize, bytes, Sizing::Exact)
}

/// The nodes of an imbl ordered tree whose entries are `keys` in order, each `entry` bytes in its
/// leaf. A run of keys `entry` bytes apart is one leaf; the branches above are modelled.
fn tree<'a, K: 'a>(v: &mut dyn Visit, keys: impl Iterator<Item = &'a K>, entry: usize) {
    let leaf = ARC + 2 * size_of::<usize>() + NODE * entry;
    let branch = ARC + (2 * size_of::<usize>() + NODE * size_of::<K>()) + 160;
    let mut leaves = 0usize;
    let mut firsts: Vec<usize> = vec![];
    let mut next = None;
    for k in keys {
        let at = k as *const K as usize;
        if next != Some(at) {
            v.unit(at, leaf, Sizing::Exact);
            if leaves % BRANCH_FILL == 0 {
                firsts.push(at);
            }
            leaves += 1;
        }
        next = Some(at + entry);
    }
    let mut nodes = leaves;
    let mut level = 0;
    while nodes > 1 {
        nodes = nodes.div_ceil(BRANCH_FILL);
        for i in 0..nodes {
            let first = firsts[(i * BRANCH_FILL.pow(level)).min(firsts.len() - 1)];
            v.unit(
                first + BRANCH_TAG + 8 * level as usize,
                branch,
                Sizing::Model,
            );
        }
        level += 1;
    }
}

/// An imbl ordered map's nodes (not what its keys and values hold).
pub fn ord_map<K: Ord + Clone, V: Clone>(v: &mut dyn Visit, map: &OrdMap<K, V>) {
    tree(v, map.iter().map(|(k, _)| k), size_of::<(K, V)>());
}

/// An imbl ordered set's nodes (not what its values hold).
pub fn ord_set<A: Ord + Clone>(v: &mut dyn Visit, set: &OrdSet<A>) {
    tree(v, set.iter(), size_of::<(A, ())>());
}

/// A std B-tree's nodes, from its keys in order: a run of keys `size_of::<K>()` apart is one
/// leaf, and a lone key sits in an inner node (modelled).
fn std_tree<'a, K: 'a>(
    v: &mut dyn Visit,
    len: usize,
    keys: impl Iterator<Item = &'a K>,
    val: usize,
) {
    if len == 0 {
        return;
    }
    let leaf = (size_of::<usize>() + 4 + 11 * size_of::<K>() + 11 * val).next_multiple_of(8);
    let mut run: Option<(usize, usize, usize)> = None; // first key, next key, keys
    let mut lone: Vec<usize> = vec![];
    let end = |v: &mut dyn Visit, run: (usize, usize, usize), lone: &mut Vec<usize>| {
        if run.2 == 1 && len > 11 {
            lone.push(run.0);
        } else {
            v.unit(run.0, leaf, Sizing::Exact);
        }
    };
    for k in keys {
        let at = k as *const K as usize;
        match run {
            Some((first, next, n)) if next == at && size_of::<K>() > 0 => {
                run = Some((first, at + size_of::<K>(), n + 1));
            }
            _ => {
                if let Some(r) = run {
                    end(v, r, &mut lone);
                }
                run = Some((at, at + size_of::<K>(), 1));
            }
        }
    }
    if let Some(r) = run {
        end(v, r, &mut lone);
    }
    for inner in lone.chunks(7) {
        v.unit(
            inner[0] + INNER_TAG,
            leaf + 12 * size_of::<usize>(),
            Sizing::Model,
        );
    }
}

/// A std B-tree map's nodes.
pub fn btree_map<K, V>(v: &mut dyn Visit, map: &BTreeMap<K, V>) {
    std_tree(v, map.len(), map.keys(), size_of::<V>());
}

/// A std B-tree set's nodes.
pub fn btree_set<A>(v: &mut dyn Visit, set: &BTreeSet<A>) {
    std_tree(v, set.len(), set.iter(), 0);
}

/// The buckets and control bytes of a std hash table, from its capacity (modelled).
pub fn hash_table<K, V, S>(v: &mut dyn Visit, map: &HashMap<K, V, S>) {
    let cap = map.capacity();
    if cap == 0 {
        return;
    }
    let buckets = match cap {
        0..4 => 4,
        4..8 => 8,
        _ => (cap * 8 / 7).next_power_of_two(),
    };
    let group = if cfg!(target_arch = "x86_64") { 16 } else { 8 };
    let slots = (buckets * size_of::<(K, V)>()).next_multiple_of(16);
    v.unit(
        map as *const HashMap<K, V, S> as usize + TABLE_TAG,
        slots + buckets + group,
        Sizing::Model,
    );
}

/// A ring buffer's room.
pub fn deque_room<T>(v: &mut dyn Visit, ring: &VecDeque<T>) {
    if ring.capacity() > 0 {
        v.unit(
            ring as *const VecDeque<T> as usize + RING_TAG,
            ring.capacity() * size_of::<T>(),
            Sizing::Exact,
        );
    }
}

/// One entry of an imbl hash map, at least: its slot with its hash. The nodes' empty slots are
/// not counted, so this is never more than the map holds.
pub fn hash_trie_entry<K, V>(v: &mut dyn Visit, key: &K) {
    v.unit(
        key as *const K as usize + TABLE_TAG,
        size_of::<(K, V)>() + 8,
        Sizing::Model,
    );
}

fn id(v: &mut dyn Visit, id: &BlockId) {
    text(v, id.as_str());
}

/// A field value's heap.
pub fn field_value(v: &mut dyn Visit, value: &FieldValue) {
    match value {
        FieldValue::Str(s) => string(v, s),
        FieldValue::List(list) => {
            if vec_room(v, list) {
                for item in list {
                    field_value(v, item);
                }
            }
        }
        FieldValue::Map(map) => {
            btree_map(v, map);
            for (k, item) in map {
                string(v, k);
                field_value(v, item);
            }
        }
        FieldValue::Null | FieldValue::Bool(_) | FieldValue::Int(_) => {}
    }
}

/// A block's heap (not the block's own allocation).
pub fn block(v: &mut dyn Visit, b: &Block) {
    id(v, &b.id);
    string(v, &b.block_type);
    if let Some(p) = &b.parent {
        id(v, p);
    }
    string(v, &b.order);
    btree_map(v, &b.fields);
    for (k, value) in &b.fields {
        string(v, k);
        field_value(v, value);
    }
    string(v, &b.body);
    btree_map(v, &b.links);
    for (k, list) in &b.links {
        string(v, k);
        if vec_room(v, list) {
            for link in list {
                id(v, &link.target);
                opt_string(v, &link.part);
            }
        }
    }
    btree_map(v, &b.pins);
    for target in b.pins.keys() {
        id(v, target);
    }
    btree_map(v, &b.foreign.links);
    for (k, list) in &b.foreign.links {
        string(v, k);
        if vec_room(v, list) {
            for link in list {
                id(v, &link.target.id);
                opt_string(v, &link.part);
            }
        }
    }
    btree_map(v, &b.foreign.pins);
    for target in b.foreign.pins.keys() {
        id(v, &target.id);
    }
}
