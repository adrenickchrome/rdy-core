//! Restatement drift (FW-CH2, D-S46DE, D-SES4J; ledger Q12): a change edits a block whose
//! previous text closely matched another block's text, and the edit touches the text they share.
//!
//! The rule is closed. A block takes part when its type has the `normative` or `informative`
//! trait, it is not a decision, and its body has at least [`DRIFT_MIN_WORDS`] words. A body is
//! compared as a set of three-word shingles ([`shingles`]); two sets match at
//! [`similarity_pct`]. Block `x` edited from text `p` to text `n` drifts from another block `y`
//! that takes part when `similarity_pct(S(p), S(y))` is at or above the pack's
//! `drift_threshold` (default 60) and some shingle that `p` and `y` share is not in `n`.
//!
//! A drift resolves only when `y` is edited or the tension is dismissed (D-S46DE); a further
//! edit of `x` keeps it (orchestrator ruling, 2026-10-10). In flight the view's net edit is
//! judged: `p` is `x`'s text where the view's chain of changes on `x` started (the first base
//! among them), `n` the live write's body, and `y` any block of the in-flight materialization
//! that no live write of the view touches (of the change or a change that shares a view with
//! it: a view that edits both opens no drift between them, as in canon, where they land
//! together); one tension per (change, `x`, `y`). In canon
//! (FW-CH6a, D-84QSN) `p` is `x`'s text when `y` last changed (as of `y`'s newest landing; `x`'s
//! first text when `x` is younger), `n` its canon body, and `y` a canon block whose newest
//! landing is strictly earlier than `x`'s. It is advisory by default and never softens.
//!
//! Candidates come from an inverted index (shingle to blocks) probed with a prefix filter: a `y`
//! at or above the threshold shares at least `ceil(t * |p| / 100)` shingles with `p`, so it
//! holds one of any `|p| - ceil(t * |p| / 100) + 1` of them; the rarest are probed. Version
//! texts are hashed once and kept by version across carries ([`TextCache`]), within the
//! cache's bounds ([`CacheCaps`]): an evicted text is hashed again from its source when read.
//!
//! The canon form runs around seeds ([`Detector::canon_seeded`]): a canon drift `(x, y)` reads
//! `x`'s history and text, `y`'s text and newest landing, and canon's landing order, nothing
//! else. A landing writes its blocks at the newest landing, so no block it writes is a `y` (a
//! `y` landed strictly before `x`), and a drift of two blocks it does not write stays as it
//! was. So a landing's drifts are those of the blocks it writes as `x`: the seeded run walks
//! the history of each seed alone. Canon's shingle index is carried across a landing too
//! ([`ShingleIndex::after`]): the entries of the blocks it writes are read again. A history
//! still arriving (a block behind the frontier has no steps, and counts as older than every
//! landing) is the exception: there the seeded run is a full run, and every canon block is in
//! its reach.
use super::index::has_trait;
use super::{DetectCx, DetectScope, Detector, Found, SideRef, TensionKind, Write, Writes};
use crate::{Materialized, RdyError};
use rdy_model::{Block, BlockId, Hash, decision};
use rdy_schema::{Pack, Trait};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

/// The fewest words a body needs to take part in restatement drift.
pub const DRIFT_MIN_WORDS: usize = 8;

thread_local! {
    /// This thread's count of canon blocks the canon form examined (see
    /// [`canon_blocks_examined`]).
    static CANON_EXAMINED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// This thread's count of candidate pairs the canon form checked (see
    /// [`candidate_pairs_checked`]).
    static PAIRS_CHECKED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// This thread's count of history steps the canon form read (see [`history_steps_read`]).
    static STEPS_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts `n` canon blocks examined.
fn examined(n: usize) {
    CANON_EXAMINED.with(|c| c.set(c.get() + n as u64));
}

/// This thread's count so far of the canon blocks drift examined in canon: each block a canon
/// shingle index reads (a whole index built, or the blocks a carried one reads again), each
/// block the canon form takes as `x`, and each candidate `y` it checks. A test reads the
/// difference over a call: a landing's carry examines what the landing writes and the blocks
/// that restate it, not every block of canon.
#[doc(hidden)]
pub fn canon_blocks_examined() -> u64 {
    CANON_EXAMINED.with(std::cell::Cell::get)
}

/// This thread's count so far of the candidate pairs the canon form checked: each block `y`
/// that shares enough shingles with an older text of an edited block `x` to be tested against
/// it, once per older text. Unlike [`canon_blocks_examined`] it does not count an index visit
/// or a block taken as `x`, so a positive count over a run says drift tested a pair. A test
/// reads the difference over a call.
#[doc(hidden)]
pub fn candidate_pairs_checked() -> u64 {
    PAIRS_CHECKED.with(std::cell::Cell::get)
}

/// This thread's count so far of the history steps the canon form read: each older version of
/// an edited block whose step it took from canon's history. A test reads the difference over a
/// call.
#[doc(hidden)]
pub fn history_steps_read() -> u64 {
    STEPS_READ.with(std::cell::Cell::get)
}

/// The most removed words [`RestatementDrift::seeds_as_y`] filters an unread seed by substring
/// before it splits the seed's body into words instead.
const SUBSTRING_FILTER_MAX: usize = 32;

/// This kind's detector.
pub struct RestatementDrift;

/// Where the log holds a landing: canon's order, never the clock (POST-LAUNCH 43); `None`
/// sorts before every landing.
type LandedAt = Option<crate::history::LandingOrder>;

/// A body as drift reads it: its word count and its shingles, sorted, each once.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Text {
    pub words: usize,
    pub set: Vec<u64>,
}

impl Text {
    /// Whether the body is long enough to take part.
    fn long(&self) -> bool {
        self.words >= DRIFT_MIN_WORDS
    }
}

/// The most entries one [`TextCache`] holds, texts and removed words together.
pub const DRIFT_CACHE_ENTRIES: usize = 4_096;
/// The most bytes one [`TextCache`] accounts as retained: its own cell, both maps' tables at
/// their capacity (keys, slots and control bytes), each entry's shared allocation (the text's
/// shingle vector, or the removed-word vector and each word, at capacity) and each slot's
/// eviction stamp. It is the cache's allocation, not the process's memory.
pub const DRIFT_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// The hard bounds of one [`TextCache`]: entries in both maps together, and accounted bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheCaps {
    pub entries: usize,
    pub bytes: usize,
}

impl CacheCaps {
    /// The bounds every cache takes unless a test set others on its thread.
    pub const DEFAULT: CacheCaps = CacheCaps {
        entries: DRIFT_CACHE_ENTRIES,
        bytes: DRIFT_CACHE_BYTES,
    };
}

thread_local! {
    /// The bounds a cache made on this thread takes (see [`drift_cache_caps_for_tests`]).
    static CAPS: std::cell::Cell<Option<CacheCaps>> = const { std::cell::Cell::new(None) };
    /// This thread's caches made, caches dropped, and the most accounted bytes a dropped one
    /// ever held (see [`drift_cache_lifetimes_for_tests`]).
    static LIFETIMES: std::cell::Cell<CacheLifetimes> = const {
        std::cell::Cell::new(CacheLifetimes { made: 0, dropped: 0, dropped_peak_bytes: 0 })
    };
}

/// Tests only: the bounds each cache made on this thread from now on takes (`None`: the
/// defaults). Returns the setting before. A cache keeps the bounds it was made with.
#[doc(hidden)]
pub fn drift_cache_caps_for_tests(caps: Option<CacheCaps>) -> Option<CacheCaps> {
    CAPS.with(|c| c.replace(caps))
}

/// How many caches this thread made and dropped, and the most accounted bytes any dropped one
/// held at once.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheLifetimes {
    pub made: u64,
    pub dropped: u64,
    pub dropped_peak_bytes: usize,
}

/// Tests only: this thread's [`CacheLifetimes`] so far. A test reads the difference over a call.
#[doc(hidden)]
pub fn drift_cache_lifetimes_for_tests() -> CacheLifetimes {
    LIFETIMES.with(std::cell::Cell::get)
}

/// What one [`TextCache`] holds: entries of each map, accounted bytes (see
/// [`DRIFT_CACHE_BYTES`]) split into the tables and the entries' payloads, the most accounted
/// bytes it held at once, and its bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheStats {
    pub texts: usize,
    pub removed: usize,
    /// Accounted bytes: `fixed + tables + payload`.
    pub bytes: usize,
    /// The cache's own cell (the shared allocation that holds both maps).
    pub fixed: usize,
    /// Both maps' tables at their capacity: keys, slots (value, eviction stamp, size) and
    /// control bytes.
    pub tables: usize,
    /// The entries' shared allocations: each text's or removed-word list's allocation and the
    /// vectors and strings it owns, at capacity.
    pub payload: usize,
    pub peak_bytes: usize,
    /// Entries evicted so far, and values too large to keep (computed, returned, not kept).
    pub evicted: u64,
    pub oversized: u64,
    pub caps: CacheCaps,
}

impl CacheStats {
    /// Both maps' entries.
    pub fn entries(&self) -> usize {
        self.texts + self.removed
    }
}

/// The [`Text`] of each version drift has read, by version (a version's text never changes),
/// and the words each edit took out ([`removed_words`]), by (from, to) version; shared by the
/// clones that hold it. One ledger bounds both maps together ([`CacheCaps`]): an insertion that
/// passes a bound evicts the least recently used entries of either map, and a value larger
/// than the byte bound is returned but not kept. Eviction drops the cache's reference only: a
/// reader keeps the value it holds, and a miss computes it again from its source.
#[derive(Clone, Debug)]
pub struct TextCache(Arc<Mutex<Cached>>);

impl Default for TextCache {
    fn default() -> TextCache {
        let caps = CAPS
            .try_with(std::cell::Cell::get)
            .ok()
            .flatten()
            .unwrap_or(CacheCaps::DEFAULT);
        // (a cache made while its thread ends counts nothing)
        let _ = LIFETIMES.try_with(|l| {
            let mut v = l.get();
            v.made += 1;
            l.set(v);
        });
        TextCache(Arc::new(Mutex::new(Cached {
            texts: HashMap::new(),
            removed: HashMap::new(),
            tick: 0,
            payload: 0,
            peak: 0,
            evicted: 0,
            oversized: 0,
            caps,
        })))
    }
}

/// An entry of either map.
#[derive(Clone, Copy, Debug)]
enum Key {
    Text(Hash),
    Removed((Hash, Hash)),
}

/// A kept value with its last use (the eviction stamp) and its accounted payload bytes.
#[derive(Debug)]
struct Slot<V> {
    value: V,
    used: u64,
    bytes: usize,
}

#[derive(Debug)]
struct Cached {
    texts: HashMap<Hash, Slot<Arc<Text>>>,
    removed: HashMap<(Hash, Hash), Slot<Arc<Vec<String>>>>,
    /// The last eviction stamp given.
    tick: u64,
    /// The sum of the slots' bytes.
    payload: usize,
    peak: usize,
    evicted: u64,
    oversized: u64,
    caps: CacheCaps,
}

impl Drop for Cached {
    fn drop(&mut self) {
        let peak = self.peak.max(self.bytes());
        // (a cache dropped while its thread ends counts nothing)
        let _ = LIFETIMES.try_with(|l| {
            let mut v = l.get();
            v.dropped += 1;
            v.dropped_peak_bytes = v.dropped_peak_bytes.max(peak);
            l.set(v);
        });
    }
}

/// The bytes a hash table of capacity `cap` with entries of type `E` allocates: its buckets
/// (a power of two above the capacity), one control byte each, and a group of control bytes
/// more, with room for alignment.
fn table_bytes<E>(cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    let buckets = (cap + 1).next_power_of_two();
    buckets * (std::mem::size_of::<E>() + 1) + 32
}

/// The accounted bytes of a kept text: its shared allocation and its shingle vector.
fn text_bytes(t: &Text) -> usize {
    ARC_HEADER + std::mem::size_of::<Text>() + t.set.capacity() * std::mem::size_of::<u64>()
}

/// The accounted bytes of a kept removed-word list: its shared allocation, its vector and
/// each word.
fn removed_bytes(r: &[String], cap: usize) -> usize {
    ARC_HEADER
        + std::mem::size_of::<Vec<String>>()
        + cap * std::mem::size_of::<String>()
        + r.iter().map(String::capacity).sum::<usize>()
}

/// The bytes a platform lock may take in an allocation of its own.
const MUTEX_BOX: usize = 64;

/// An `Arc`'s two counts, before its value.
const ARC_HEADER: usize = 2 * std::mem::size_of::<usize>();

impl Cached {
    fn tables(&self) -> usize {
        table_bytes::<(Hash, Slot<Arc<Text>>)>(self.texts.capacity())
            + table_bytes::<((Hash, Hash), Slot<Arc<Vec<String>>>)>(self.removed.capacity())
    }

    /// The cell: the shared allocation of the lock and both maps, and room for a platform
    /// lock kept in an allocation of its own.
    fn fixed() -> usize {
        ARC_HEADER + std::mem::size_of::<Mutex<Cached>>() + MUTEX_BOX
    }

    fn bytes(&self) -> usize {
        Self::fixed() + self.tables() + self.payload
    }

    fn entries(&self) -> usize {
        self.texts.len() + self.removed.len()
    }

    fn stamp(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    fn get_text(&mut self, v: &Hash) -> Option<Arc<Text>> {
        let used = self.stamp();
        let slot = self.texts.get_mut(v)?;
        slot.used = used;
        Some(Arc::clone(&slot.value))
    }

    fn get_removed(&mut self, k: &(Hash, Hash)) -> Option<Arc<Vec<String>>> {
        let used = self.stamp();
        let slot = self.removed.get_mut(k)?;
        slot.used = used;
        Some(Arc::clone(&slot.value))
    }

    /// Keeps `t` for `v` (or returns the kept one), within the bounds.
    fn put_text(&mut self, v: Hash, t: Arc<Text>) -> Arc<Text> {
        if let Some(kept) = self.get_text(&v) {
            return kept;
        }
        let bytes = text_bytes(&t);
        if !self.fits(bytes) {
            return t;
        }
        let used = self.stamp();
        self.payload += bytes;
        self.texts.insert(
            v,
            Slot {
                value: Arc::clone(&t),
                used,
                bytes,
            },
        );
        self.settle();
        t
    }

    /// Keeps `r` for `k` (or returns the kept one), within the bounds.
    fn put_removed(&mut self, k: (Hash, Hash), r: Arc<Vec<String>>) -> Arc<Vec<String>> {
        if let Some(kept) = self.get_removed(&k) {
            return kept;
        }
        let bytes = removed_bytes(&r, r.capacity());
        if !self.fits(bytes) {
            return r;
        }
        let used = self.stamp();
        self.payload += bytes;
        self.removed.insert(
            k,
            Slot {
                value: Arc::clone(&r),
                used,
                bytes,
            },
        );
        self.settle();
        r
    }

    /// Whether a value of `bytes` may be kept at all: some entry is allowed and the value alone
    /// is within the byte bound. A larger one is counted and not kept.
    fn fits(&mut self, bytes: usize) -> bool {
        if self.caps.entries == 0 || bytes > self.caps.bytes {
            self.oversized += u64::from(self.caps.entries > 0);
            return false;
        }
        true
    }

    /// Brings the cache within its bounds after an insertion, and notes its peak. Past a bound
    /// it evicts the least recently used entries of either map down to an eighth under each
    /// bound (so a full cache does not sort its stamps on every insertion), and shrinks a
    /// table its entries no longer need before it evicts more for bytes. The sort runs under
    /// the lock, over at most the entry bound's stamps; no value is computed here.
    fn settle(&mut self) {
        let (entries, bytes) = (self.caps.entries, self.caps.bytes);
        if self.entries() > entries || self.bytes() > bytes {
            let low = |cap: usize| cap - cap / 8;
            let (low_entries, low_bytes) = (low(entries), low(bytes));
            let mut order: Vec<(u64, Key)> = self
                .texts
                .iter()
                .map(|(k, s)| (s.used, Key::Text(*k)))
                .chain(self.removed.iter().map(|(k, s)| (s.used, Key::Removed(*k))))
                .collect();
            order.sort_unstable_by_key(|(used, _)| *used);
            let mut shrunk = false;
            for (_, key) in order {
                if self.entries() <= low_entries {
                    if self.bytes() <= low_bytes {
                        break;
                    }
                    if !shrunk {
                        shrunk = true;
                        self.shrink();
                        if self.bytes() <= low_bytes {
                            break;
                        }
                    }
                }
                self.evict(key);
            }
            if self.bytes() > bytes {
                self.shrink();
            }
        }
        self.peak = self.peak.max(self.bytes());
    }

    /// Drops the entry for `key`: the cache's reference to its value, not the value a reader
    /// holds.
    fn evict(&mut self, key: Key) {
        let bytes = match key {
            Key::Text(k) => self.texts.remove(&k).map(|s| s.bytes),
            Key::Removed(k) => self.removed.remove(&k).map(|s| s.bytes),
        };
        if let Some(b) = bytes {
            self.payload -= b;
            self.evicted += 1;
        }
    }

    /// Shrinks both tables to what their entries need.
    fn shrink(&mut self) {
        self.texts.shrink_to_fit();
        self.removed.shrink_to_fit();
    }

    fn stats(&self) -> CacheStats {
        CacheStats {
            texts: self.texts.len(),
            removed: self.removed.len(),
            bytes: self.bytes(),
            fixed: Self::fixed(),
            tables: self.tables(),
            payload: self.payload,
            peak_bytes: self.peak.max(self.bytes()),
            evicted: self.evicted,
            oversized: self.oversized,
            caps: self.caps,
        }
    }
}

impl TextCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, Cached> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Tests only: an empty cache with bounds `caps`.
    #[doc(hidden)]
    pub fn with_caps_for_tests(caps: CacheCaps) -> TextCache {
        let prev = drift_cache_caps_for_tests(Some(caps));
        let cache = TextCache::default();
        drift_cache_caps_for_tests(prev);
        cache
    }

    /// Whether version `v`'s text is kept (its last use unchanged).
    pub fn holds(&self, v: &Hash) -> bool {
        self.lock().texts.contains_key(v)
    }

    /// Version `v`'s kept text, marked used.
    pub(crate) fn get(&self, v: &Hash) -> Option<Arc<Text>> {
        self.lock().get_text(v)
    }

    /// Keeps `t` as version `v`'s text when it fits (the kept one when `v`'s is kept already),
    /// and returns it. `t` is computed before the lock is taken.
    pub(crate) fn put(&self, v: Hash, t: Text) -> Arc<Text> {
        let t = Arc::new(t);
        self.lock().put_text(v, t)
    }

    /// The kept words edit `k` (from, to) took out, marked used.
    fn removed(&self, k: &(Hash, Hash)) -> Option<Arc<Vec<String>>> {
        self.lock().get_removed(k)
    }

    /// Keeps `r` as the words edit `k` took out when it fits, and returns it (or the kept one).
    fn put_removed(&self, k: (Hash, Hash), r: Arc<Vec<String>>) -> Arc<Vec<String>> {
        self.lock().put_removed(k, r)
    }

    /// Tests only: keeps `body`'s text as version `v`'s and returns it.
    #[doc(hidden)]
    pub fn put_body_for_tests(&self, v: Hash, body: &str) -> Arc<Text> {
        self.put(v, text_of(body))
    }

    /// Tests only: keeps `words` as the words edit (`from`, `to`) took out and returns them.
    #[doc(hidden)]
    pub fn put_removed_for_tests(
        &self,
        from: Hash,
        to: Hash,
        words: Vec<String>,
    ) -> Arc<Vec<String>> {
        self.put_removed((from, to), Arc::new(words))
    }

    /// Tests only: whether the words edit (`from`, `to`) took out are kept (use unchanged).
    #[doc(hidden)]
    pub fn holds_removed_for_tests(&self, from: Hash, to: Hash) -> bool {
        self.lock().removed.contains_key(&(from, to))
    }

    /// What the cache holds now.
    pub fn stats(&self) -> CacheStats {
        self.lock().stats()
    }
}

/// The [`Text`] of `body`: lowercased, split on every character that is not a letter or a digit,
/// empty words dropped; each run of three consecutive words is one shingle.
pub fn text_of(body: &str) -> Text {
    let lower = body.to_lowercase();
    let words: Vec<&str> = words_of(&lower).collect();
    text_of_words(&words)
}

/// The words of `lower` (a lowercased body), as [`text_of`] splits them.
fn words_of(lower: &str) -> impl Iterator<Item = &str> {
    lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
}

/// The [`Text`] of a body split into `words` (see [`text_of`]).
fn text_of_words(words: &[&str]) -> Text {
    let mut buf = Vec::with_capacity(64);
    let mut set: Vec<u64> = words
        .windows(3)
        .map(|w| shingle(&mut buf, w[0], w[1], w[2]))
        .collect();
    set.sort_unstable();
    set.dedup();
    Text {
        words: words.len(),
        set,
    }
}

/// One shingle's hash: the first 8 bytes, read little-endian, of
/// `Hash::of("rdy-shingle\0" + the three words joined by one space)`. `buf` is scratch space.
fn shingle(buf: &mut Vec<u8>, a: &str, b: &str, c: &str) -> u64 {
    buf.clear();
    buf.extend_from_slice(b"rdy-shingle\0");
    buf.extend_from_slice(a.as_bytes());
    buf.push(b' ');
    buf.extend_from_slice(b.as_bytes());
    buf.push(b' ');
    buf.extend_from_slice(c.as_bytes());
    let h = Hash::of(buf);
    let mut first = [0u8; 8];
    first.copy_from_slice(&h.0[..8]);
    u64::from_le_bytes(first)
}

/// The shingles of `text`: each run of three consecutive words, hashed (see [`text_of`]).
pub fn shingles(text: &str) -> BTreeSet<u64> {
    text_of(text).set.into_iter().collect()
}

/// `|A ∩ B| * 100 / |A ∪ B|`, rounded down; 0 when both are empty.
pub fn similarity_pct(a: &BTreeSet<u64>, b: &BTreeSet<u64>) -> u32 {
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let shared = small.iter().filter(|s| large.contains(s)).count() as u64;
    let union = (a.len() + b.len()) as u64 - shared;
    if union == 0 {
        return 0;
    }
    (shared * 100 / union) as u32
}

/// How many shingles two sorted sets share (a merge).
fn shared(a: &[u64], b: &[u64]) -> usize {
    let (mut i, mut j, mut n) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                n += 1;
                i += 1;
                j += 1;
            }
        }
    }
    n
}

/// [`similarity_pct`] of two sorted sets.
fn similarity(a: &[u64], b: &[u64]) -> u32 {
    let n = shared(a, b) as u64;
    let union = (a.len() + b.len()) as u64 - n;
    if union == 0 {
        return 0;
    }
    (n * 100 / union) as u32
}

/// How many of a set of `len` shingles a prefix filter probes at threshold `t`: any
/// `len - ceil(t * len / 100) + 1` of them meet every set that matches at `t` or more (a match
/// shares at least `ceil(t * len / 100)`). All of them at `t` = 0; none above 100.
fn probe_len(len: usize, t: u32) -> usize {
    let need = (len * t as usize).div_ceil(100);
    (len + 1).saturating_sub(need).min(len)
}

/// Whether sorted sets `a` and `b` can match at `t` or more, a cheap filter that never drops a
/// match. A match shares at least `k = ceil(t * max(|a|, |b|) / 100)` shingles (at least 1), so
/// the smaller is at least `k` long, and (the prefix filtering principle, in value order) the
/// smallest shared shingle is among the first `|a| - k + 1` of `a` and the first `|b| - k + 1`
/// of `b`.
fn may_match(a: &[u64], b: &[u64], t: u32) -> bool {
    let k = (a.len().max(b.len()) * t as usize).div_ceil(100).max(1);
    if k > a.len().min(b.len()) {
        return false;
    }
    shared(&a[..a.len() - k + 1], &b[..b.len() - k + 1]) > 0
}

/// Whether `b`'s type takes part: it has the `normative` or `informative` trait and is not a
/// decision. The body's length is checked apart.
pub(crate) fn restating_type(pack: &Pack, b: &Block) -> bool {
    b.block_type != decision::DECISION
        && (has_trait(pack, b, Trait::Normative) || has_trait(pack, b, Trait::Informative))
}

/// Whether text `p` (its shingles), edited to `n`, drifts from `y`: they match at `threshold` or
/// more, and some shingle `p` and `y` share is not in `n`.
pub(crate) fn drifts(p: &[u64], y: &[u64], n: &[u64], threshold: u32) -> bool {
    similarity(p, y) >= threshold
        && p.iter()
            .any(|s| y.binary_search(s).is_ok() && n.binary_search(s).is_err())
}

/// An inverted index over the blocks of one materialization that take part: each block's
/// text, and the blocks that hold each shingle. Its maps share structure, so the index of the
/// canon after a landing is this one with the landing's blocks read again
/// ([`ShingleIndex::after`]), at a cost that follows those blocks.
#[derive(Clone, Debug, Default)]
pub struct ShingleIndex {
    sets: imbl::HashMap<BlockId, Arc<Text>>,
    holders: imbl::HashMap<u64, Vec<BlockId>>,
}

impl ShingleIndex {
    /// The index of the blocks in `blocks` that take part. `known` gives a block's text when it
    /// was already read (so it is not hashed again).
    pub(crate) fn of<'b>(
        pack: &Pack,
        blocks: impl IntoIterator<Item = &'b Block>,
        known: impl Fn(&Block) -> Option<Arc<Text>>,
    ) -> Self {
        let mut ix = ShingleIndex::default();
        let mut read = 0;
        for b in blocks {
            read += 1;
            ix.put(pack, b, &known);
        }
        examined(read);
        ix
    }

    /// Adds `b` when it takes part.
    fn put(&mut self, pack: &Pack, b: &Block, known: &impl Fn(&Block) -> Option<Arc<Text>>) {
        if !restating_type(pack, b) {
            return;
        }
        let t = known(b).unwrap_or_else(|| Arc::new(text_of(&b.body)));
        if !t.long() {
            return;
        }
        for s in &t.set {
            self.holders.entry(*s).or_default().push(b.id.clone());
        }
        self.sets.insert(b.id.clone(), t);
    }

    /// This index (of a materialization before some writes) with the entries of `blocks` read
    /// again from `m`, the materialization after them: each block's old entry removed, and its
    /// entry in `m` added when it takes part there. When `blocks` holds every block whose
    /// version differs between the two, it equals [`ShingleIndex::of`] `m` (each shingle's
    /// holders as a set: the order of a holder list is never read). Structure shared; the cost
    /// follows `blocks` and the holders of their shingles.
    pub(crate) fn after<'b>(
        &self,
        pack: &Pack,
        m: &Materialized,
        blocks: impl IntoIterator<Item = &'b BlockId>,
        known: impl Fn(&Block) -> Option<Arc<Text>>,
    ) -> ShingleIndex {
        let mut ix = self.clone();
        let mut read = 0;
        for id in blocks {
            read += 1;
            if let Some(old) = ix.sets.remove(id) {
                for s in &old.set {
                    let gone = ix.holders.get_mut(s).is_some_and(|h| {
                        h.retain(|b| b != id);
                        h.is_empty()
                    });
                    if gone {
                        ix.holders.remove(s);
                    }
                }
            }
            if let Some(b) = m.get(id) {
                ix.put(pack, b, &known);
            }
        }
        examined(read);
        ix
    }

    /// How many blocks it indexes.
    pub fn len(&self) -> usize {
        self.sets.len()
    }

    /// Whether it indexes no block.
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }

    /// `b`'s text, when it takes part.
    pub fn text_of(&self, b: &BlockId) -> Option<&Arc<Text>> {
        self.sets.get(b)
    }

    /// The blocks that hold shingle `s`, in no set order.
    pub fn holders(&self, s: u64) -> &[BlockId] {
        self.holders.get(&s).map_or(&[][..], Vec::as_slice)
    }

    /// The blocks that may match `p` at `t` or more: the holders of `p`'s [`probe_len`] rarest
    /// shingles (fewest holders first, then by value). A superset of the matches.
    pub fn probe(&self, p: &[u64], t: u32) -> BTreeSet<&BlockId> {
        let mut counted: Vec<(usize, u64)> =
            p.iter().map(|s| (self.holders(*s).len(), *s)).collect();
        counted.sort_unstable();
        counted
            .iter()
            .take(probe_len(p.len(), t))
            .flat_map(|(_, s)| self.holders(*s))
            .collect()
    }
}

/// The text of version `v` of block `b`: from the cache, else from canon's index or
/// materialization when `v` is canon's version, else from a write of `v`, else from the store.
fn version_text(cx: &DetectCx<'_>, b: &BlockId, v: &Hash) -> Result<Arc<Text>, RdyError> {
    let cache = cx.writes.texts();
    if let Some(t) = cache.get(v) {
        return Ok(t);
    }
    if cx.canon_m()?.version_of(b) == Some(*v)
        && let Some(ix) = cx.canon_shingles_if_built()
        && let Some(t) = ix.text_of(b)
    {
        return Ok(Arc::clone(t));
    }
    Ok(cache.put(*v, text_of(&version_body(cx, b, v)?)))
}

/// The body of version `v` of block `b`: from canon's materialization when `v` is canon's
/// version, else from a write of `v`, else from the store.
fn version_body(cx: &DetectCx<'_>, b: &BlockId, v: &Hash) -> Result<String, RdyError> {
    let canon = cx.canon_m()?;
    if canon.version_of(b) == Some(*v)
        && let Some(block) = canon.get(b)
    {
        return Ok(block.body.clone());
    }
    if let Some(block) = cx
        .writes
        .on(b)
        .iter()
        .find(|w| w.version == Some(*v))
        .and_then(|w| w.new.as_deref())
    {
        return Ok(block.body.clone());
    }
    Ok(cx.st.reader().get_block(v)?.body)
}

/// The words edit `e` took out: for each shingle of `p` that is not in `n`, its longest word
/// (the first when two tie), each once. Every `y` that `e` drifts from holds a removed shingle,
/// so it holds one of these words (barring a 64-bit hash collision). Kept by (start, version).
fn removed_words(cx: &DetectCx<'_>, e: &Edit) -> Result<Arc<Vec<String>>, RdyError> {
    let Some(v) = e.w.version else {
        return Ok(Arc::default());
    };
    let key = (e.start, v);
    let cache = cx.writes.texts();
    if let Some(r) = cache.removed(&key) {
        return Ok(r);
    }
    let gone: Vec<u64> =
        e.p.set
            .iter()
            .copied()
            .filter(|s| e.n.set.binary_search(s).is_err())
            .collect();
    let mut out: Vec<String> = vec![];
    if !gone.is_empty() {
        let lower = version_body(cx, &e.w.block, &e.start)?.to_lowercase();
        let words: Vec<&str> = words_of(&lower).collect();
        let mut buf = Vec::with_capacity(64);
        for w in words.windows(3) {
            if gone
                .binary_search(&shingle(&mut buf, w[0], w[1], w[2]))
                .is_ok()
            {
                let mut longest = w[0];
                for word in &w[1..] {
                    if word.len() > longest.len() {
                        longest = word;
                    }
                }
                out.push(longest.to_string());
            }
        }
        out.sort();
        out.dedup();
    }
    Ok(cache.put_removed(key, Arc::new(out)))
}

/// The blocks the scope moved away from canon that take part, with their texts, and, for a run
/// that probes many edits, the moved blocks that hold each shingle (by position).
struct Moved {
    blocks: Vec<(BlockId, Arc<Text>)>,
    holders: Option<HashMap<u64, Vec<usize>>>,
}

/// From this many edits on, a run indexes the moved blocks instead of scanning them per edit.
const MOVED_INDEX_FROM: usize = 16;

impl Moved {
    /// The moved blocks of `cx`'s scope (none in canon), indexed when `edits` is large.
    fn of(cx: &DetectCx<'_>, edits: usize) -> Result<Moved, RdyError> {
        let mut blocks = vec![];
        for (y, v) in cx.moved_blocks()?.iter() {
            let yt = version_text(cx, y, v)?;
            if yt.long() {
                blocks.push((y.clone(), yt));
            }
        }
        let holders = (edits >= MOVED_INDEX_FROM).then(|| {
            let mut h: HashMap<u64, Vec<usize>> = HashMap::new();
            for (i, (_, yt)) in blocks.iter().enumerate() {
                for s in &yt.set {
                    h.entry(*s).or_default().push(i);
                }
            }
            h
        });
        Ok(Moved { blocks, holders })
    }

    /// The moved blocks that may match `p` at `t` or more.
    fn probe<'m>(&'m self, p: &[u64], t: u32) -> Vec<&'m (BlockId, Arc<Text>)> {
        let Some(h) = &self.holders else {
            return self
                .blocks
                .iter()
                .filter(|(_, yt)| may_match(p, &yt.set, t))
                .collect();
        };
        let none: &[usize] = &[];
        let held = |s: &u64| h.get(s).map_or(none, Vec::as_slice);
        let mut counted: Vec<(usize, u64)> = p.iter().map(|s| (held(s).len(), *s)).collect();
        counted.sort_unstable();
        let at: BTreeSet<usize> = counted
            .iter()
            .take(probe_len(p.len(), t))
            .flat_map(|(_, s)| held(s).iter().copied())
            .collect();
        at.into_iter().map(|i| &self.blocks[i]).collect()
    }
}

/// The blocks of the scope's materialization other than `x` that take part and may match `p`,
/// with their texts: canon's blocks the scope did not move (from canon's index) and the moved
/// ones.
fn restating(
    cx: &DetectCx<'_>,
    moved: &Moved,
    x: &BlockId,
    p: &[u64],
    t: u32,
) -> Result<Vec<(BlockId, Arc<Text>)>, RdyError> {
    let canon = cx.canon_shingles()?;
    let mut out = vec![];
    let inflight = cx.scope() == DetectScope::Inflight;
    let (m, canon_m) = (cx.inflight_m()?, cx.canon_m()?);
    for y in canon.probe(p, t) {
        if y == x || (inflight && m.version_of(y) != canon_m.version_of(y)) {
            continue;
        }
        if let Some(yt) = canon.text_of(y) {
            out.push((y.clone(), Arc::clone(yt)));
        }
    }
    for (y, yt) in moved.probe(p, t) {
        if y != x {
            out.push((y.clone(), Arc::clone(yt)));
        }
    }
    Ok(out)
}

/// The version `w`'s view started its chain of changes on `w.block` from: `w`'s base, followed
/// back through each write on the block, of a change that shares a view with `w`'s, that wrote
/// it (never one change twice). `None` when the chain starts with a create, or `w` has no base.
fn chain_start(cx: &DetectCx<'_>, w: &Write) -> Option<Hash> {
    let mut base = w.base?;
    let mut used = vec![w.change];
    loop {
        let before = cx.writes.on(&w.block).iter().find(|o| {
            o.version == Some(base)
                && !used.contains(&o.change)
                && cx.writes.common_view(&o.change, &w.change)
        });
        let Some(o) = before else {
            return Some(base);
        };
        used.push(o.change);
        base = o.base?;
    }
}

/// One live edit as drift judges it: the write, the version its view started from, that
/// version's text `p` (8 words or more) and the new text `n`.
struct Edit {
    w: Arc<Write>,
    start: Hash,
    p: Arc<Text>,
    n: Arc<Text>,
}

impl Edit {
    /// Whether the edit took out a shingle of `p` (else it drifts from nothing).
    fn removes(&self) -> bool {
        self.p
            .set
            .iter()
            .any(|s| self.n.set.binary_search(s).is_err())
    }
}

/// Whether a live write of change `c`, or of a change that shares a view with `c`, writes `y`:
/// the view edited `y` too, so its edit of another block opens no drift with `y` (in canon they
/// land together, and a drift needs `y`'s landing strictly before `x`'s).
fn view_wrote(cx: &DetectCx<'_>, c: &Hash, y: &BlockId) -> bool {
    cx.writes
        .on(y)
        .iter()
        .any(|o| o.live && (o.change == *c || cx.writes.common_view(&o.change, c)))
}

/// `w` as an [`Edit`], when it is a live update of a type that takes part whose view started
/// from a text of 8 words or more.
fn edit_of(cx: &DetectCx<'_>, w: &Arc<Write>) -> Result<Option<Edit>, RdyError> {
    let (true, Some(new), Some(v)) = (w.live, w.new.as_deref(), w.version) else {
        return Ok(None);
    };
    if !restating_type(cx.st.pack(), new) {
        return Ok(None);
    }
    let Some(start) = chain_start(cx, w) else {
        return Ok(None);
    };
    let p = version_text(cx, &w.block, &start)?;
    if !p.long() {
        return Ok(None);
    }
    let n = version_text(cx, &w.block, &v)?;
    Ok(Some(Edit {
        w: Arc::clone(w),
        start,
        p,
        n,
    }))
}

/// A seed that takes part, as the seeds-as-`y` pass first sees it: its text when it was read,
/// else its body (not hashed yet).
enum Seed<'b> {
    Read(Arc<Text>),
    Unread(&'b str),
}

/// Whether `body` has at least [`DRIFT_MIN_WORDS`] words (see [`text_of`]), counting no further.
/// An ASCII body splits the same before and after lowercasing, so it is not lowercased.
fn long_enough(body: &str) -> bool {
    let nth = |lower: &str| words_of(lower).nth(DRIFT_MIN_WORDS - 1).is_some();
    if body.is_ascii() {
        nth(body)
    } else {
        nth(&body.to_lowercase())
    }
}

/// The drifts found, by (`x`, change, `y`), each with its write.
type Pairs = BTreeMap<(BlockId, Hash, BlockId), Arc<Write>>;

impl RestatementDrift {
    /// The in-flight form. A full run checks every live edit. A run around `seeds` checks the
    /// live edits of the seeds (as `x`) and, for each seed that takes part, every live edit whose
    /// starting text the seed may restate (the seed as `y`).
    fn inflight(
        cx: &DetectCx<'_>,
        seeds: Option<&BTreeSet<BlockId>>,
        out: &mut Vec<Found>,
    ) -> Result<(), RdyError> {
        let t = cx.st.pack().drift_threshold();
        let mut pairs = Pairs::new();
        // the seeds' edits (or all of them), as x
        let mut as_x = vec![];
        match seeds {
            Some(seeds) => {
                for s in seeds {
                    for w in cx.writes.on(s) {
                        as_x.extend(edit_of(cx, w)?);
                    }
                }
            }
            None => {
                for w in cx.writes.live() {
                    as_x.extend(edit_of(cx, w)?);
                }
            }
        }
        let moved = if as_x.is_empty() {
            Moved {
                blocks: vec![],
                holders: None,
            }
        } else {
            Moved::of(cx, as_x.len())?
        };
        for e in &as_x {
            for (y, yt) in restating(cx, &moved, &e.w.block, &e.p.set, t)? {
                if !view_wrote(cx, &e.w.change, &y) && drifts(&e.p.set, &yt.set, &e.n.set, t) {
                    pairs.insert((e.w.block.clone(), e.w.change, y), Arc::clone(&e.w));
                }
            }
        }
        if let Some(seeds) = seeds {
            Self::seeds_as_y(cx, seeds, t, &mut pairs)?;
        }
        for ((x, change, y), w) in pairs {
            let Some((side, version)) = cx.side_at(&y)? else {
                continue;
            };
            out.push(Found {
                kind: TensionKind::RestatementDrift,
                summary: format!(
                    "{x} (change {}) changed text that {y} restates",
                    change.short()
                ),
                stable: cx.stable(&y)?,
                involved: vec![cx.of_write(&w), cx.involved(side, &y, version)?],
            });
        }
        Ok(())
    }

    /// The seeds as `y`, against every live edit that took out a shingle. A seed's text is
    /// hashed only when some such edit may drift from it: the seed takes part, it has enough
    /// words to share the shingles the smallest match needs, and it holds a word some edit took
    /// out ([`removed_words`]). Nothing is hashed when no seed takes part or no edit qualifies.
    fn seeds_as_y(
        cx: &DetectCx<'_>,
        seeds: &BTreeSet<BlockId>,
        t: u32,
        pairs: &mut Pairs,
    ) -> Result<(), RdyError> {
        let m = cx.inflight_m()?;
        let cache = cx.writes.texts();
        // the seeds that take part: their text when it was read, else their body (at most 8
        // words are counted; nothing is lowercased for an ASCII body, nothing is hashed)
        let mut cands: Vec<(&BlockId, Hash, Seed<'_>)> = vec![];
        for y in seeds {
            let (Some(block), Some(v)) = (m.get(y), m.version_of(y)) else {
                continue;
            };
            if !restating_type(cx.st.pack(), block) {
                continue;
            }
            match cache.get(&v) {
                Some(yt) if yt.long() => cands.push((y, v, Seed::Read(yt))),
                Some(_) => {}
                None if long_enough(&block.body) => cands.push((y, v, Seed::Unread(&block.body))),
                None => {}
            }
        }
        if cands.is_empty() {
            return Ok(());
        }
        let mut edits = vec![];
        for w in cx.writes.live() {
            edits.extend(edit_of(cx, w)?.filter(Edit::removes));
        }
        // a match shares at least this many shingles with some edit's p (and a drift at least 1)
        let Some(need) = edits
            .iter()
            .map(|e| (e.p.set.len() * t as usize).div_ceil(100).max(1))
            .min()
        else {
            return Ok(());
        };
        let mut removed: Option<BTreeSet<String>> = None;
        for (y, v, seen) in cands {
            let yt = match seen {
                Seed::Read(yt) => yt,
                Seed::Unread(body) => {
                    if removed.is_none() {
                        let mut r = BTreeSet::new();
                        for e in &edits {
                            r.extend(removed_words(cx, e)?.iter().cloned());
                        }
                        removed = Some(r);
                    }
                    let Some(removed) = &removed else {
                        continue;
                    };
                    // a word of y is a substring of its lowercased body: a cheap first filter
                    // while few words were removed (it costs removed words × body; past
                    // SUBSTRING_FILTER_MAX the body is split once and each word looked up)
                    let lower = body.to_lowercase();
                    if removed.len() <= SUBSTRING_FILTER_MAX
                        && !removed.iter().any(|w| lower.contains(w.as_str()))
                    {
                        continue;
                    }
                    let words: Vec<&str> = words_of(&lower).collect();
                    // y has at most words - 2 shingles
                    if words.len().saturating_sub(2) < need
                        || !words.iter().any(|w| removed.contains(*w))
                    {
                        continue;
                    }
                    cache.put(v, text_of_words(&words))
                }
            };
            for e in &edits {
                if e.w.block != *y
                    && !view_wrote(cx, &e.w.change, y)
                    && may_match(&e.p.set, &yt.set, t)
                    && drifts(&e.p.set, &yt.set, &e.n.set, t)
                {
                    pairs.insert((e.w.block.clone(), e.w.change, y.clone()), Arc::clone(&e.w));
                }
            }
        }
        Ok(())
    }

    /// The canon form: for each canon block `x` of a type that takes part, each older version
    /// `p` of it against the canon blocks that restate `p` and whose newest landing falls while
    /// `p` was `x`'s text (or before `x`'s first text), strictly before `x`'s newest landing.
    /// Over the canon a landing would give ([`DetectCx::landed`]), `n` is the text that landing
    /// gives `x`, and a block the landing writes is never a `y` (its newest landing is that
    /// landing, never before `x`'s). A block it creates has no canon history: its drifts are
    /// the landing form's.
    ///
    /// With `seeds`, only the seeds are taken as `x` (see the module docs): every drift whose
    /// `x` is a seed, which is every drift that involves a block a landing writes. A history
    /// still arriving runs in full.
    fn canon(
        cx: &DetectCx<'_>,
        seeds: Option<&BTreeSet<BlockId>>,
        out: &mut Vec<Found>,
    ) -> Result<(), RdyError> {
        let seeds = match seeds {
            Some(s) if !partial(cx)? => Some(s),
            _ => None,
        };
        let pack = cx.st.pack();
        let t = pack.drift_threshold();
        let m = cx.canon_m()?;
        let before = cx.canon_before_m()?;
        let mut steps = cx.st.canon_steps()?;
        // the blocks taken as x: a block the landing creates has no canon history
        let xs: Vec<&Block> = match seeds {
            None => m.iter().filter(|b| restating_type(pack, b)).collect(),
            Some(seeds) => seeds
                .iter()
                .filter_map(|x| m.get(x))
                .filter(|b| restating_type(pack, b))
                .collect(),
        };
        let xs: Vec<&Block> = xs
            .into_iter()
            .filter(|b| !(cx.landing_writes(&b.id) && before.get(&b.id).is_none()))
            .collect();
        examined(xs.len());
        // each x's newest landing; the change and base of its canon version
        let mut newest = Newest::default();
        let mut edited: Vec<(BlockId, Hash, LandedAt, Hash)> = vec![];
        let mut landings: Vec<LandedAt> = vec![];
        for b in xs {
            // a block last written behind an incomplete history's frontier has no steps here
            let Some(s) = steps.current(&b.id)? else {
                continue;
            };
            let (c, step) = (s.0, &s.1);
            if seeds.is_none() && text_of_len(&b.body) >= DRIFT_MIN_WORDS {
                landings.push(step.landed_at);
            }
            if let Some(base) = step.base {
                edited.push((b.id.clone(), c, step.landed_at, base));
            }
            newest.known.insert(b.id.clone(), step.landed_at);
        }
        // the full run reads every block that takes part, so it knows the oldest landing a y
        // can have (no y is older) and the landings a y can have, and cuts each walk short with
        // them. A run around seeds reads only the seeds: it reads a y's newest landing when it
        // meets it, and walks each seed's history whole (with every block's steps at hand, the
        // cuts drop no drift)
        let bounds = match seeds {
            None => {
                landings.sort();
                // no y can be older than the oldest landing among them
                let Some(floor) = landings.first().cloned() else {
                    return Ok(());
                };
                newest.whole = true;
                Some(Bounds { floor, landings })
            }
            Some(_) => None,
        };
        let moved = Moved {
            blocks: vec![],
            holders: None,
        };
        let mut found: Vec<(BlockId, BlockId)> = vec![];
        for (x, c, x_landed, base) in edited {
            if bounds.as_ref().is_some_and(|b| x_landed <= b.floor) {
                continue;
            }
            let Some(xb) = m.get(&x) else { continue };
            let n = text_of(&xb.body);
            let mut used: HashSet<Hash> = HashSet::from([c]);
            // the step whose landing bounds the next interval (none yet: x's newest landing),
            // kept without a copy of the landing
            let mut hi_at: Option<crate::history::Step> = None;
            let mut version = Some(base);
            while let Some(v) = version {
                let Some(s) = steps.step(&v, &x, &used)? else {
                    break;
                };
                let (c, step) = (s.0, &s.1);
                used.insert(c);
                STEPS_READ.with(|n| n.set(n.get() + 1));
                let hi = hi_at.as_ref().map_or(&x_landed, |h| &h.1.landed_at);
                // the landings p was x's text through: [its landing, hi); the first text's from
                // before every landing
                let lo = step.base.is_some().then_some(&step.landed_at);
                if bounds.as_ref().is_none_or(|b| b.any_in(lo, hi)) {
                    let p = older_text(cx, &steps, &v)?;
                    if p.long() {
                        for (y, yt) in restating(cx, &moved, &x, &p.set, t)? {
                            if cx.landing_writes(&y) {
                                continue;
                            }
                            examined(1);
                            PAIRS_CHECKED.with(|n| n.set(n.get() + 1));
                            let y_landed = newest.of(&mut steps, &y)?;
                            if lo.is_none_or(|lo| &y_landed >= lo)
                                && &y_landed < hi
                                && drifts(&p.set, &yt.set, &n.set, t)
                            {
                                found.push((x.clone(), y));
                            }
                        }
                    }
                }
                let lower = &step.landed_at < hi;
                version = step.base;
                if lower {
                    hi_at = Some(s);
                }
                if let Some(b) = &bounds
                    && hi_at.as_ref().map_or(&x_landed, |h| &h.1.landed_at) <= &b.floor
                {
                    break;
                }
            }
        }
        for (x, y) in found {
            let (Some((xs, xv)), Some((ys, yv))) = (cx.canon_side(&x)?, cx.canon_side(&y)?) else {
                continue;
            };
            out.push(Found {
                kind: TensionKind::RestatementDrift,
                summary: format!("{x} (canon) changed text that {y} restates"),
                stable: cx.stable(&y)?,
                involved: vec![
                    cx.involved(xs, &x, Some(xv))?,
                    cx.involved(ys, &y, Some(yv))?,
                ],
            });
        }
        Ok(())
    }

    /// A candidate's landing run (`cx` reads the canon the landing would give in its in-flight
    /// scope, [`DetectCx::with_canon_groups`]), around `seeds` (the blocks the landing writes,
    /// with the blocks of the canon drifts it drops): the landing form, and the canon form
    /// around the seeds over that canon, as a canon run of it would find them. Canon's shingle
    /// index is carried to that canon across the seeds when it is built. A tension across
    /// projects is the landing form's (it has a change side), as a run of the landing form
    /// alone keeps it.
    fn candidate(
        &self,
        cx: &DetectCx<'_>,
        seeds: &BTreeSet<BlockId>,
        out: &mut Vec<Found>,
    ) -> Result<(), RdyError> {
        Self::inflight(cx, Some(seeds), out)?;
        let mut across = vec![];
        self.across(cx, Some(seeds), &mut across)?;
        out.extend(across.into_iter().filter(|f| {
            f.involved
                .iter()
                .any(|i| matches!(i.side, SideRef::Change(_)))
        }));
        let empty = Writes::empty();
        let landed = cx.landed(&empty);
        if let Some(ix) = cx.canon_shingles_if_built() {
            carry_shingles(&landed, &ix, seeds)?;
        }
        Self::canon(&landed, Some(seeds), out)
    }
}

/// Whether `cx`'s canon history is still arriving (behind its frontier a block has no steps).
fn partial(cx: &DetectCx<'_>) -> Result<bool, RdyError> {
    Ok(cx.st.history_frontier()?.is_some())
}

/// What a full canon run knows of every block that takes part: the oldest newest landing
/// (`floor`) and every newest landing of a block long enough to restate (`landings`, sorted).
struct Bounds {
    floor: LandedAt,
    landings: Vec<LandedAt>,
}

impl Bounds {
    /// Whether some block that may restate has its newest landing in `[lo, hi)` (`lo` none:
    /// from before every landing).
    fn any_in(&self, lo: Option<&LandedAt>, hi: &LandedAt) -> bool {
        let from = lo.map_or(0, |lo| self.landings.partition_point(|l| l < lo));
        self.landings.get(from).is_some_and(|l| l < hi)
    }
}

/// Each block's newest landing as the canon form reads it: every block that takes part, for a
/// full run (`whole`); else the blocks read so far, and a block met as `y` read when met.
#[derive(Default)]
struct Newest {
    known: HashMap<BlockId, LandedAt>,
    whole: bool,
}

impl Newest {
    /// `y`'s newest landing (`None` when it has no steps: older than every landing).
    fn of(
        &mut self,
        steps: &mut crate::history::CanonSteps<'_>,
        y: &BlockId,
    ) -> Result<LandedAt, RdyError> {
        if let Some(l) = self.known.get(y) {
            return Ok(*l);
        }
        if self.whole {
            return Ok(None);
        }
        let l = steps.current(y)?.and_then(|s| s.1.landed_at);
        self.known.insert(y.clone(), l);
        Ok(l)
    }
}

/// Seeds canon's shingle index in `cx`, when it is not built yet, with `prev` (the index of the
/// canon before a landing) carried across `written` (a superset of the blocks the landing
/// writes) over `cx`'s canon ([`ShingleIndex::after`]). A built index stays.
pub(crate) fn carry_shingles(
    cx: &DetectCx<'_>,
    prev: &ShingleIndex,
    written: &BTreeSet<BlockId>,
) -> Result<(), RdyError> {
    if cx.canon_shingles_if_built().is_some() {
        return Ok(());
    }
    let m = cx.canon_m()?;
    let texts = cx.writes.texts();
    let ix = prev.after(cx.st.pack(), &m, written, |b| {
        m.version_of(&b.id).and_then(|v| texts.get(&v))
    });
    cx.seed_canon_shingles(Arc::new(ix));
    Ok(())
}

/// The number of words in `body` (see [`text_of`]), without hashing.
fn text_of_len(body: &str) -> usize {
    words_of(&body.to_lowercase()).count()
}

/// The text of an older canon version `v`: from the cache, else read with `steps`.
fn older_text(
    cx: &DetectCx<'_>,
    steps: &crate::history::CanonSteps<'_>,
    v: &Hash,
) -> Result<Arc<Text>, RdyError> {
    let cache = cx.writes.texts();
    if let Some(t) = cache.get(v) {
        return Ok(t);
    }
    Ok(cache.put(*v, text_of(&steps.body(v)?)))
}

impl Detector for RestatementDrift {
    fn kind(&self) -> TensionKind {
        TensionKind::RestatementDrift
    }
    fn across(
        &self,
        cx: &DetectCx<'_>,
        seeds: Option<&BTreeSet<BlockId>>,
        out: &mut Vec<Found>,
    ) -> Result<(), RdyError> {
        super::foreign::run(cx, self.kind(), seeds, out, super::foreign::drift)
    }

    /// A canon drift reads only its two blocks' histories and texts and canon's landing order,
    /// and no block a landing writes is a `y` (see the module docs): a landing carries the canon
    /// part around the blocks it writes.
    fn canon_seeded(&self) -> bool {
        true
    }

    /// None in flight. In canon, none while the history is complete; while it is still
    /// arriving, every canon block that takes part (the seeded run is a full run there, and
    /// so is the carry).
    fn reach(
        &self,
        cx: &DetectCx<'_>,
        _seeds: &BTreeSet<BlockId>,
    ) -> Result<BTreeSet<BlockId>, RdyError> {
        if cx.scope() == DetectScope::Inflight || !partial(cx)? {
            return Ok(BTreeSet::new());
        }
        let pack = cx.st.pack();
        Ok(cx
            .canon_m()?
            .iter()
            .filter(|b| restating_type(pack, b))
            .map(|b| b.id.clone())
            .collect())
    }

    fn detect(
        &self,
        cx: &DetectCx<'_>,
        seeds: Option<&BTreeSet<BlockId>>,
        out: &mut Vec<Found>,
    ) -> Result<(), RdyError> {
        match (cx.scope(), seeds) {
            // the canon part: a full run, or around a landing's blocks
            (DetectScope::Canon, _) => Self::canon(cx, seeds, out),
            // a candidate's landing run also reports the canon drifts around its seeds that the
            // canon the landing would give holds
            (DetectScope::Inflight, Some(seeds)) if cx.canon_groups() => {
                self.candidate(cx, seeds, out)
            }
            // across projects (repo links, D-Y49PX): a delivered change of a pinned block, in
            // flight here; the canon form follows the foreign state and is joined per build
            (DetectScope::Inflight, _) => {
                Self::inflight(cx, seeds, out)?;
                self.across(cx, seeds, out)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn cc7_shingles_and_similarity() {
        let a = shingles("The retry limit is five seconds for every job.");
        let b = shingles("the RETRY limit is five seconds, for every job");
        assert_eq!(
            similarity_pct(&a, &b),
            100,
            "case and punctuation do not count"
        );
        let c = shingles("The retry limit is ten seconds for every job.");
        assert!(similarity_pct(&a, &c) < 60, "{}", similarity_pct(&a, &c));
        assert_eq!(similarity_pct(&BTreeSet::new(), &BTreeSet::new()), 0);
    }

    /// The prefix filter keeps every pair that matches: [`may_match`] and [`ShingleIndex::probe`]
    /// find each set at or above the threshold, over pseudo-random sets.
    #[test]
    fn cc7_the_prefix_filter_never_drops_a_match() {
        let mut seed: u64 = 0x5eed;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed >> 33
        };
        let sets: Vec<BTreeSet<u64>> = (0..200)
            .map(|_| {
                let len = 1 + next() % 30;
                (0..len).map(|_| next() % 40).collect()
            })
            .collect();
        let mut ix = ShingleIndex::default();
        for (i, set) in sets.iter().enumerate() {
            let id = BlockId::parse(&format!("p-{:05X}", i + 0x10000)).expect("id");
            for s in set {
                ix.holders.entry(*s).or_default().push(id.clone());
            }
            ix.sets.insert(
                id,
                Arc::new(Text {
                    words: set.len() + 2,
                    set: set.iter().copied().collect(),
                }),
            );
        }
        let mut matched = 0;
        for t in [1, 30, 60, 99, 100] {
            for (i, a) in sets.iter().enumerate() {
                let av: Vec<u64> = a.iter().copied().collect();
                let probed = ix.probe(&av, t);
                for (j, b) in sets.iter().enumerate() {
                    let bv: Vec<u64> = b.iter().copied().collect();
                    assert_eq!(similarity(&av, &bv), similarity_pct(a, b));
                    if similarity_pct(a, b) < t {
                        continue;
                    }
                    matched += 1;
                    assert!(may_match(&av, &bv, t), "may_match {i} {j} at {t}");
                    let id = BlockId::parse(&format!("p-{:05X}", j + 0x10000)).expect("id");
                    assert!(probed.contains(&id), "probe {i} {j} at {t}");
                }
            }
        }
        assert!(matched > 1000, "{matched}");
        assert_eq!(probe_len(10, 60), 5);
        assert_eq!(probe_len(10, 100), 1);
        assert_eq!(probe_len(10, 0), 10);
        assert_eq!(probe_len(0, 60), 0);
    }

    /// A distinct version id for test entries.
    fn v(i: u32) -> Hash {
        Hash::of(format!("version {i}").as_bytes())
    }

    /// A body of `n` words that differs with `i`.
    fn body(i: u32, n: usize) -> String {
        (0..n)
            .map(|w| format!("w{i}x{w}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Whether `c`'s holdings are within its bounds, and its bytes add up.
    fn within(c: &TextCache, what: &str) {
        let s = c.stats();
        assert!(s.entries() <= s.caps.entries, "{what}: {s:?}");
        assert!(s.bytes <= s.caps.bytes, "{what}: {s:?}");
        assert_eq!(s.bytes, s.fixed + s.tables + s.payload, "{what}: {s:?}");
    }

    /// r6901: one ledger bounds both maps together, in entries and in accounted bytes (keys,
    /// table capacity, the values' vectors and strings at capacity, the eviction stamps), after
    /// every insertion, replacement and hit; the least recently used entry goes first.
    #[test]
    fn r6901_drift_cache_bounds_entries_and_bytes() {
        // a small bound in entries: the least recently used of either map goes first
        let c = TextCache::with_caps_for_tests(CacheCaps {
            entries: 4,
            bytes: 1 << 20,
        });
        for i in 0..3 {
            c.put_body_for_tests(v(i), &body(i, 12));
            within(&c, "put");
        }
        c.put_removed_for_tests(v(0), v(1), vec!["w0x3".into()]);
        within(&c, "removed");
        assert!(c.get(&v(0)).is_some(), "a hit marks v0 used");
        within(&c, "hit");
        // a replacement of a held key keeps one entry and its value
        let kept = c.get(&v(2)).expect("v2");
        let again = c.put_body_for_tests(v(2), &body(2, 12));
        assert!(Arc::ptr_eq(&kept, &again), "the held value is returned");
        assert_eq!(c.stats().entries(), 4);
        within(&c, "replace");
        // a fifth entry evicts the least recently used: v1 (v0 was hit, v2 replaced)
        c.put_body_for_tests(v(3), &body(3, 12));
        within(&c, "fifth");
        assert!(!c.holds(&v(1)), "v1 was the least recently used");
        assert!(c.holds(&v(0)) && c.holds(&v(2)) && c.holds(&v(3)));
        assert!(c.holds_removed_for_tests(v(0), v(1)));
        assert_eq!(c.stats().evicted, 1);
        // a removed-word entry is evicted like a text
        for i in 10..14 {
            c.put_body_for_tests(v(i), &body(i, 12));
            within(&c, "more");
        }
        assert!(!c.holds_removed_for_tests(v(0), v(1)));

        // a small bound in bytes: the tables count at capacity, the values at capacity
        let cap = 6 * 1024;
        let c = TextCache::with_caps_for_tests(CacheCaps {
            entries: 4_096,
            bytes: cap,
        });
        let mut payload = 0;
        for i in 0..200 {
            if i % 3 == 0 {
                let words: Vec<String> = (0..6).map(|w| format!("removed{i}word{w}")).collect();
                c.put_removed_for_tests(v(i), v(i + 1000), words);
            } else {
                let t = c.put_body_for_tests(v(i), &body(i, 10 + (i as usize % 40)));
                payload += t.set.len() * 8;
            }
            within(&c, "bytes");
            if i % 7 == 0 {
                c.get(&v(i / 2));
                within(&c, "bytes hit");
            }
        }
        let s = c.stats();
        assert!(s.evicted > 100, "{s:?}");
        assert!(s.tables > 0 && s.payload > 0, "{s:?}");
        assert!(payload > cap, "the workload passed the bound: {payload}");

        // the defaults: 4,096 entries and 8 MiB
        let c = TextCache::with_caps_for_tests(CacheCaps::DEFAULT);
        for i in 0..5_000 {
            c.put_body_for_tests(v(i), &body(i, 9));
        }
        within(&c, "defaults");
        let s = c.stats();
        assert_eq!(s.caps.entries, DRIFT_CACHE_ENTRIES);
        assert_eq!(s.caps.bytes, 8 * 1024 * 1024);
        assert!(s.entries() <= 4_096 && s.evicted >= 904, "{s:?}");
        assert!(s.peak_bytes <= s.caps.bytes, "{s:?}");
    }

    /// r6901: a value larger than the byte bound is computed and returned, and not kept; a
    /// smaller one still is.
    #[test]
    fn r6901_oversized_value_is_not_retained() {
        let c = TextCache::with_caps_for_tests(CacheCaps {
            entries: 64,
            bytes: 8 * 1024,
        });
        let big = body(1, 2_000);
        let t = c.put_body_for_tests(v(1), &big);
        assert_eq!(*t, text_of(&big), "the value is returned whole");
        assert!(!c.holds(&v(1)));
        let words: Vec<String> = (0..500).map(|w| format!("removedword{w}")).collect();
        let r = c.put_removed_for_tests(v(1), v(2), words.clone());
        assert_eq!(*r, words);
        assert!(!c.holds_removed_for_tests(v(1), v(2)));
        let s = c.stats();
        assert_eq!((s.entries(), s.oversized, s.payload), (0, 2, 0), "{s:?}");
        within(&c, "oversized");
        c.put_body_for_tests(v(3), &body(3, 12));
        assert!(c.holds(&v(3)));
        within(&c, "small");
        // no entry at all: every value is computed and returned
        let c = TextCache::with_caps_for_tests(CacheCaps {
            entries: 0,
            bytes: 8 * 1024,
        });
        assert_eq!(
            *c.put_body_for_tests(v(4), &body(4, 12)),
            text_of(&body(4, 12))
        );
        assert_eq!(c.stats().entries(), 0);
    }

    /// r6901: eviction drops the cache's reference only. A reader that holds a value across its
    /// eviction keeps it whole; once it drops it, nothing holds it. A value only the cache held
    /// is released when it is evicted.
    #[test]
    fn r6901_eviction_releases_obsolete_owners() {
        let c = TextCache::with_caps_for_tests(CacheCaps {
            entries: 2,
            bytes: 1 << 20,
        });
        let reader = c.put_body_for_tests(v(1), &body(1, 12));
        let alone = Arc::downgrade(&c.put_body_for_tests(v(2), &body(2, 12)));
        let words = Arc::downgrade(&c.put_removed_for_tests(v(2), v(3), vec!["w2x4".into()]));
        assert!(!c.holds(&v(1)), "v1 evicted while its reader holds it");
        assert_eq!(Arc::strong_count(&reader), 1, "only the reader holds v1");
        assert_eq!(
            *reader,
            text_of(&body(1, 12)),
            "the reader's value is whole"
        );
        let held = Arc::downgrade(&reader);
        drop(reader);
        assert!(
            held.upgrade().is_none(),
            "v1 is released once its reader drops it"
        );
        c.put_body_for_tests(v(4), &body(4, 12));
        c.put_body_for_tests(v(5), &body(5, 12));
        assert!(
            alone.upgrade().is_none(),
            "v2, held by the cache alone, is released"
        );
        assert!(words.upgrade().is_none(), "the removed words are released");
        // a miss computes the value again, equal to the one evicted
        assert!(c.get(&v(1)).is_none());
        assert_eq!(
            *c.put_body_for_tests(v(1), &body(1, 12)),
            text_of(&body(1, 12))
        );
        within(&c, "after");
        // a dropped cache releases every value it held, and its lifetime is counted
        let before = drift_cache_lifetimes_for_tests();
        let c = TextCache::with_caps_for_tests(CacheCaps::DEFAULT);
        let kept = Arc::downgrade(&c.put_body_for_tests(v(6), &body(6, 12)));
        let peak = c.stats().bytes;
        drop(c);
        let after = drift_cache_lifetimes_for_tests();
        assert!(kept.upgrade().is_none());
        assert_eq!(after.made - before.made, 1);
        assert_eq!(after.dropped - before.dropped, 1);
        assert!(after.dropped_peak_bytes >= peak);
    }

    mod fresh {
        use super::super::*;
        use crate::tensions::Tension;
        use crate::{Rdy, Session, WriteRequest};
        use rdy_model::Role;
        use serde_json::{Value, json};

        const SAID: &str =
            "Every job retries for five seconds and then reports a failure to the owner.";

        fn writer(view: &str) -> Session {
            Session::human(format!("human:{view}"), Role::Writer).unwrap()
        }

        fn founder() -> Session {
            Session::human("human:founder".into(), Role::Approver).unwrap()
        }

        fn put(r: &mut Rdy, view: &str, ops: Value) -> crate::WriteResult {
            r.write(
                &writer(view),
                WriteRequest {
                    view: view.into(),
                    ops: serde_json::from_value(ops).unwrap(),
                    justification: None,
                    message: format!("write to {view}"),
                },
            )
            .unwrap_or_else(|e| panic!("write to {view}: {e}"))
        }

        fn upd(r: &mut Rdy, view: &str, id: &BlockId, body: &str) {
            put(
                r,
                view,
                json!([{"op": "update", "id": id.to_string(), "body": body}]),
            );
        }

        /// Answers each open item of `view`'s change plan that readiness gates (a tension item
        /// confirmed; an item on stable content by its first allowed act), as rdy-qa's intake
        /// does before a propose.
        fn answer_items(r: &mut Rdy, view: &str) {
            use crate::plan::api::{ItemState, PlanAnswerInput, PlanRow};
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
                        kind if i.stable => *crate::plan::allowed_acts(kind).first()?,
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
                r.answer_plan(&writer(view), view, chunk).unwrap();
            }
        }

        fn propose(r: &mut Rdy, view: &str) -> String {
            answer_items(r, view);
            r.propose(&writer(view), view, view, Some("test summary"))
                .unwrap_or_else(|e| panic!("propose {view}: {e}"))
                .id
        }

        fn land(r: &mut Rdy, view: &str) {
            let p = propose(r, view);
            r.land(&founder(), &p)
                .unwrap_or_else(|e| panic!("land {view}: {e}"));
        }

        /// Every tension of a set, whole, by id.
        fn whole(set: &crate::tensions::TensionSet) -> Vec<Tension> {
            let mut out: Vec<Tension> = set.iter().map(|t| (**t).clone()).collect();
            out.sort_by_key(|t| t.id);
            out
        }

        /// What step `case` left: the state's set (carried, under the small bounds) equals a
        /// build with no cache at all and a build with the default bounds, tension by tension;
        /// the logged transitions hold every move; each listed proposal's tensions, refusals
        /// included, equal those a reopened handle (a fresh set, default bounds) lists. Returns
        /// whether the set was carried.
        fn same(mut r: Rdy, case: &str, small: CacheCaps, proposals: &[&str]) -> (Rdy, bool) {
            let st = r.read();
            let carried = whole(&st.tensions().unwrap());
            drift_cache_caps_for_tests(Some(CacheCaps {
                entries: 0,
                bytes: 0,
            }));
            let uncached = whole(&st.tensions_rebuilt().unwrap());
            drift_cache_caps_for_tests(None);
            let defaults = whole(&st.tensions_rebuilt().unwrap());
            drift_cache_caps_for_tests(Some(small));
            assert_eq!(carried, uncached, "{case}: carried against uncached");
            assert_eq!(carried, defaults, "{case}: carried against the defaults");
            let was = st.tensions_carried() == Some(true);
            if let Some(s) = st.drift_cache_stats() {
                assert!(
                    s.entries() <= small.entries && s.bytes <= small.bytes,
                    "{case}: {s:?}"
                );
            }
            assert_eq!(
                r.fsck().unwrap().unlogged_moves,
                0,
                "{case}: unlogged moves"
            );
            let listed = |st: &crate::ReadState| -> Vec<String> {
                proposals
                    .iter()
                    .map(|view| {
                        let changes = st.included(view);
                        let (infos, more) = st
                            .proposal_tensions(view, &changes, &BTreeSet::new(), usize::MAX)
                            .unwrap();
                        format!("{view}: {more} {infos:?}")
                    })
                    .collect()
            };
            if !proposals.is_empty() {
                let here = listed(&st);
                drop(st);
                let root = r.root().to_path_buf();
                r.close().unwrap();
                drift_cache_caps_for_tests(None);
                r = Rdy::open(&root).unwrap();
                let fresh = listed(&r.read());
                drift_cache_caps_for_tests(Some(small));
                assert_eq!(here, fresh, "{case}: proposal tensions against a fresh set");
            }
            (r, was)
        }

        /// r6901: with a bound so small that drift evicts on nearly every read, every step's
        /// tension set equals a build with no cache and one with the default bounds: drifts
        /// opened, re-keyed when a side moves, gone when a view writes x back, resolved when y
        /// is edited, dismissed, across an alternative set, a removal, a landing (the canon
        /// form, carried), a pack change and an incomplete history; the logged transitions
        /// hold every move, and a proposal lists the same tensions and refusals as a fresh set.
        #[test]
        fn r6901_eviction_equals_fresh_detection() {
            let small = CacheCaps {
                entries: 3,
                bytes: 4 * 1024,
            };
            let before = drift_cache_caps_for_tests(Some(small));
            let d = tempfile::tempdir().unwrap();
            let mut r = Rdy::init(d.path(), "rdy-standard").unwrap();
            let w = put(
                &mut r,
                "seed",
                json!([
                    {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "jobs", "title": "Jobs", "doc_type": "page"}},
                    {"op": "create", "type": "prose", "id": "$x", "parent": "$d", "body": SAID},
                    {"op": "create", "type": "doc", "id": "$e", "fields": {"name": "ops", "title": "Ops", "doc_type": "page"}},
                    {"op": "create", "type": "prose", "id": "$y", "parent": "$e", "body": format!("In short: {SAID}")},
                    {"op": "create", "type": "prose", "id": "$z", "parent": "$e", "body": format!("Note: {SAID}")},
                    {"op": "create", "type": "prose", "id": "$u", "parent": "$d", "body": format!("Also: {SAID} Always.")}
                ]),
            );
            let id = |k: &str| BlockId::parse(&w.created[k]).unwrap();
            let (x, y, z, u) = (id("$x"), id("$y"), id("$z"), id("$u"));
            land(&mut r, "seed");
            let mut carried = 0;
            let mut step = |r: Rdy, case: &str, proposals: &[&str]| -> Rdy {
                let (r, was) = same(r, case, small, proposals);
                carried += usize::from(was);
                r
            };
            r = step(r, "seeded", &[]);
            upd(
                &mut r,
                "a",
                &x,
                "Every job retries for ten seconds and then reports a failure to the owner.",
            );
            r = step(r, "x edited", &[]);
            upd(&mut r, "b", &y, &format!("In short: {SAID} Today."));
            r = step(r, "y edited, still restating", &[]);
            upd(
                &mut r,
                "a",
                &x,
                "Every job retries for twenty seconds and then reports a failure to the owner.",
            );
            r = step(r, "x edited again", &[]);
            upd(&mut r, "a", &x, SAID);
            r = step(r, "x written back", &[]);
            upd(
                &mut r,
                "a",
                &x,
                "Every job retries for a minute and then reports a failure to the owner.",
            );
            r = step(r, "x edited once more", &[]);
            let drift = r
                .read()
                .tensions()
                .unwrap()
                .iter()
                .find(|t| t.kind == TensionKind::RestatementDrift && t.blocks().contains(&z))
                .map(|t| t.id.to_string())
                .expect("a drift with z");
            r.dismiss_tension(&founder(), &drift, "the note may lag")
                .unwrap();
            r = step(r, "dismissed", &[]);
            // two members of one alternative set, each editing u
            upd(
                &mut r,
                "p",
                &u,
                "Also: every job retries for an hour and then reports a failure to the owner. Always.",
            );
            upd(
                &mut r,
                "q",
                &u,
                "Also: every job retries for a day and then reports a failure to the owner. Always.",
            );
            r.alt_create(
                &writer("p"),
                "How long?",
                None,
                &[
                    crate::alt::AltMemberInput {
                        label: "hour".into(),
                        view: "p".into(),
                    },
                    crate::alt::AltMemberInput {
                        label: "day".into(),
                        view: "q".into(),
                    },
                ],
            )
            .unwrap();
            r = step(r, "alternatives", &[]);
            put(&mut r, "b", json!([{"op": "delete", "id": z.to_string()}]));
            r = step(r, "z removed", &[]);
            propose(&mut r, "b");
            r = step(r, "b proposed", &["b"]);
            land(&mut r, "a");
            r = step(r, "a landed", &["b"]);
            upd(
                &mut r,
                "c",
                &u,
                "Also: some jobs retry and report to the owner when it fails. Always.",
            );
            r = step(r, "u edited in flight", &[]);
            land(&mut r, "c");
            r = step(r, "c landed: a canon drift resolved", &[]);
            // a pack change: drift needs identical texts now
            let root = r.root().to_path_buf();
            r.close().unwrap();
            std::fs::write(
                root.join(".rdy/packs/strict.yaml"),
                "name: strict\nversion: \"1\"\nextends: rdy-standard\ncoverage:\n  drift_threshold: 90\n",
            )
            .unwrap();
            std::fs::write(root.join(".rdy.yaml"), "pack: strict\n").unwrap();
            // (the moves the pack makes are logged by the first batch after open, the write)
            let mut r = Rdy::open(&root).unwrap();
            upd(&mut r, "e", &y, &format!("In short: {SAID} Tomorrow."));
            r = step(r, "y edited under the new pack", &[]);
            // an incomplete history: the first batch after open reconciles in full
            r.close().unwrap();
            crate::transition_cache::partial_history_for_tests(&root, true);
            let mut r = Rdy::open(&root).unwrap();
            upd(
                &mut r,
                "e",
                &x,
                "Every job retries for a week and then reports a failure to the owner.",
            );
            r = step(r, "incomplete history", &[]);
            crate::transition_cache::partial_history_for_tests(&root, false);
            land(&mut r, "e");
            r = step(r, "e landed", &[]);
            let s = r.read().drift_cache_stats().expect("a built set");
            drift_cache_caps_for_tests(before);
            assert!(carried >= 5, "the carry ran: {carried} steps");
            assert!(s.evicted > 0, "the small bound evicted: {s:?}");
        }
    }
}
