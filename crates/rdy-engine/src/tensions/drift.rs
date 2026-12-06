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
//! texts are hashed once and kept by version across carries ([`TextCache`]).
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

/// The [`Text`] of each version drift has read, by version (a version's text never changes),
/// and the words each edit took out ([`removed_words`]), by (from, to) version; shared by the
/// clones that hold it.
#[derive(Clone, Debug, Default)]
pub struct TextCache(Arc<Mutex<Cached>>);

#[derive(Debug, Default)]
struct Cached {
    texts: HashMap<Hash, Arc<Text>>,
    removed: HashMap<(Hash, Hash), Arc<Vec<String>>>,
}

impl TextCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, Cached> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether version `v`'s text was read (hashed) and kept.
    pub fn holds(&self, v: &Hash) -> bool {
        self.get(v).is_some()
    }

    pub(crate) fn get(&self, v: &Hash) -> Option<Arc<Text>> {
        self.lock().texts.get(v).cloned()
    }

    fn put(&self, v: Hash, t: Text) -> Arc<Text> {
        Arc::clone(self.lock().texts.entry(v).or_insert_with(|| Arc::new(t)))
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
    if let Some(r) = cache.lock().removed.get(&key) {
        return Ok(Arc::clone(r));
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
    let out = Arc::new(out);
    cache.lock().removed.insert(key, Arc::clone(&out));
    Ok(out)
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
}
