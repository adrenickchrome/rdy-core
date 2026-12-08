//! The shared index the detectors read: the in-flight writes (with their liveness and their name,
//! text, supersede and reference indexes), a canon index memoised per canon build, and the
//! detection context that joins them to the published state.
use super::drift::{ShingleIndex, TextCache, restating_type};
use super::{DetectScope, Involved, SideRef};
use crate::brief::{effective_lifecycle, effective_stable};
use crate::lexicon::Lexicon;
use crate::{InflightSet, Materialized, RdyError, ReadState, Scope};
use imbl::OrdMap;
use rdy_graph::{DerivedStatus, Edge, EdgeKind, Graph, IMPACT_LINKS, SUSPECT_LINKS, edges_of};
use rdy_model::entity::{aliases, name_keys};
use rdy_model::{Block, BlockId, Change, FieldValue, Hash, Justification, Op, decision};
use rdy_schema::{Pack, Trait, supporting};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, OnceLock};

/// One in-flight change's write of one block: its base (`None` for a create), the version it
/// writes and the block (`None` for a delete), and whether it is live: current in some view of
/// the change. A change that writes a block twice is one write: the first op's base, the last
/// op's block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Write {
    pub change: Hash,
    pub block: BlockId,
    pub base: Option<Hash>,
    pub version: Option<Hash>,
    pub new: Option<Arc<Block>>,
    pub live: bool,
}

/// What the detectors read about one in-flight change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeFacts {
    pub id: Hash,
    pub deps: Vec<Hash>,
    pub actor: String,
    pub run: Option<String>,
    /// The change's justification, as stored. Whether it justifies a block is judged per view
    /// ([`DetectCx::justifies`]): a `Reflects` needs each source it cites in the judged view.
    pub justification: Option<Justification>,
    /// The open views whose set holds the change, sorted.
    pub views: Vec<String>,
    /// The blocks the change writes, sorted.
    pub blocks: Vec<BlockId>,
    /// The change's provenance time, in ms.
    pub at_ms: i64,
}

/// A live decision write that supersedes a target, with the part it names (`None`: the whole).
pub type Superseding = (Arc<Write>, Option<String>);

/// One change's writes, by block: the first op's base and the last op's block.
type ChangeWrites = BTreeMap<BlockId, (Option<Hash>, Option<Block>)>;

/// The writes of every in-flight change, indexed by block and by change, with the indexes the
/// detectors share (built from live writes only).
#[derive(Clone, Debug, Default)]
pub struct Writes {
    /// Every write on a block, by change.
    by_block: OrdMap<BlockId, Vec<Arc<Write>>>,
    /// Every write of a change, by block.
    by_change: OrdMap<Hash, Vec<Arc<Write>>>,
    changes: OrdMap<Hash, ChangeFacts>,
    /// Live writes whose block defines a name, by each of its name keys ([`name_keys_of`]).
    named: OrdMap<String, Vec<Arc<Write>>>,
    /// Live writes whose block is normative, by normalized text.
    texted: OrdMap<Hash, Vec<Arc<Write>>>,
    /// Live decision writes that supersede a target, by target, with the part superseded.
    superseding: OrdMap<BlockId, Vec<Superseding>>,
    /// Live decision writes that supersede or revoke a target, by target, each once.
    retiring: OrdMap<BlockId, Vec<Arc<Write>>>,
    /// Live writes whose block has a premise or pointing edge to a block, by that block.
    pointing: OrdMap<BlockId, Vec<(Arc<Write>, Edge)>>,
    /// The words and shingles of the versions restatement drift has read (by version, so pure),
    /// shared by every carry from one build.
    texts: TextCache,
}

impl Writes {
    /// No writes: what the canon scope reads.
    pub fn empty() -> Writes {
        Writes::default()
    }

    /// The writes of the changes in `set` (each read once), their liveness and the indexes. A
    /// write `(c, b)` is live when some view of `c` includes no other change that writes `b` and
    /// lists `c` in its deps.
    pub fn build(st: &ReadState, set: &InflightSet) -> Result<Writes, RdyError> {
        let mut read = Vec::with_capacity(set.changes.len());
        for c in &set.changes {
            read.push((*c, st.reader().change(c)?));
        }
        let per_change: BTreeMap<Hash, ChangeWrites> = read
            .iter()
            .map(|(c, change)| (*c, writes_of(change)))
            .collect();
        // the views in which a later change overwrote (c, b): it writes b and depends on c
        let no_views: Vec<String> = vec![];
        let views_of = |c: &Hash| set.views_of.get(c).unwrap_or(&no_views);
        let mut overwritten: HashMap<(Hash, &BlockId), BTreeSet<&str>> = HashMap::new();
        for (r, change) in &read {
            for b in per_change[r].keys() {
                for d in &change.deps {
                    if d != r && per_change.get(d).is_some_and(|w| w.contains_key(b)) {
                        overwritten
                            .entry((*d, b))
                            .or_default()
                            .extend(views_of(r).iter().map(String::as_str));
                    }
                }
            }
        }
        let pack = st.pack();
        let min_words = pack.duplicate_text_min_words();
        let mut w = Writes::default();
        for (c, change) in &read {
            let views = views_of(c);
            let mut blocks = vec![];
            let mut own = vec![];
            for (b, (base, new)) in &per_change[c] {
                let gone = overwritten.get(&(*c, b));
                let live = views
                    .iter()
                    .any(|v| gone.is_none_or(|g| !g.contains(v.as_str())));
                let write = Arc::new(Write {
                    change: *c,
                    block: b.clone(),
                    base: *base,
                    version: new.as_ref().map(Block::version_hash),
                    new: new.clone().map(Arc::new),
                    live,
                });
                w.by_block
                    .entry(b.clone())
                    .or_default()
                    .push(Arc::clone(&write));
                blocks.push(b.clone());
                if live {
                    w.index_live(pack, min_words, &write);
                }
                own.push(write);
            }
            w.by_change.insert(*c, own);
            w.changes.insert(
                *c,
                ChangeFacts {
                    id: *c,
                    deps: change.deps.clone(),
                    actor: change.provenance.actor.clone(),
                    run: change.provenance.run.clone(),
                    justification: change.justification.clone(),
                    views: views.clone(),
                    blocks,
                    at_ms: change.provenance.at_ms,
                },
            );
        }
        Ok(w)
    }

    /// Whether `set` is the set these writes were built from plus `change` (new, and in no view
    /// that held these changes): every other change in the same views.
    pub(crate) fn extends_to(&self, set: &InflightSet, change: &Hash) -> bool {
        set.changes.len() == self.changes.len() + 1
            && !self.changes.contains_key(change)
            && set.views_of.contains_key(change)
            && self
                .changes
                .values()
                .all(|f| set.views_of.get(&f.id) == Some(&f.views))
    }

    /// These writes with in-flight change `change` (just committed to `view`) added: its writes,
    /// the liveness of every write on the blocks it writes, and their index entries, as
    /// [`Writes::build`] over the state's in-flight set computes them. When that set is not
    /// these writes' set plus `change`, the full build.
    pub fn with_change(
        &self,
        st: &ReadState,
        change: Hash,
        view: &str,
    ) -> Result<Writes, RdyError> {
        let set = st.inflight_set()?;
        if !self.extends_to(&set, &change) {
            return Writes::build(st, &set);
        }
        let read = st.reader().change(&change)?;
        let mine = writes_of(&read);
        let views = set
            .views_of
            .get(&change)
            .cloned()
            .unwrap_or_else(|| vec![view.to_string()]);
        let pack = st.pack();
        let min_words = pack.duplicate_text_min_words();
        let mut w = self.clone();
        w.changes.insert(
            change,
            ChangeFacts {
                id: change,
                deps: read.deps.clone(),
                actor: read.provenance.actor.clone(),
                run: read.provenance.run.clone(),
                justification: read.justification.clone(),
                views,
                blocks: mine.keys().cloned().collect(),
                at_ms: read.provenance.at_ms,
            },
        );
        let mut own = Vec::with_capacity(mine.len());
        let mut touched = IndexKeys::default();
        for (b, (base, new)) in mine {
            let before = w.by_block.get(&b).cloned().unwrap_or_default();
            // the old live writes on b leave the indexes: only the keys they were filed under,
            // so a change that writes many blocks costs per block, not per block walked before
            let mut old = IndexKeys::default();
            for x in before.iter().filter(|x| x.live) {
                old.add(pack, min_words, x);
            }
            w.unindex_block(&old, &b);
            touched.extend(old);
            let at = before.partition_point(|x| x.change < change);
            let mut writes: Vec<Arc<Write>> = before;
            writes.insert(
                at,
                Arc::new(Write {
                    change,
                    block: b.clone(),
                    base,
                    version: new.as_ref().map(Block::version_hash),
                    new: new.map(Arc::new),
                    live: true,
                }),
            );
            // the liveness of every write on b, from the changes that write b
            let writers: Vec<Hash> = writes.iter().map(|x| x.change).collect();
            let mut next = Vec::with_capacity(writes.len());
            for x in &writes {
                let views = w
                    .changes
                    .get(&x.change)
                    .map(|f| f.views.as_slice())
                    .unwrap_or(&[]);
                let gone: BTreeSet<&str> = writers
                    .iter()
                    .filter(|r| **r != x.change)
                    .filter_map(|r| w.changes.get(r))
                    .filter(|f| f.deps.contains(&x.change))
                    .flat_map(|f| f.views.iter().map(String::as_str))
                    .collect();
                let live = views.iter().any(|v| !gone.contains(v.as_str()));
                let y = if live == x.live {
                    Arc::clone(x)
                } else {
                    Arc::new(Write {
                        live,
                        ..(**x).clone()
                    })
                };
                next.push(y);
            }
            for y in &next {
                if y.live {
                    touched.add(pack, min_words, y);
                    w.index_live(pack, min_words, y);
                }
                if y.change == change {
                    own.push(Arc::clone(y));
                } else if let Some(list) = w.by_change.get_mut(&y.change)
                    && let Some(slot) = list.iter_mut().find(|z| z.block == b)
                {
                    *slot = Arc::clone(y);
                }
            }
            w.by_block.insert(b, next);
        }
        w.by_change.insert(change, own);
        w.sort_index(&touched);
        Ok(w)
    }

    /// These writes after the in-flight set became `set`, where `changed` are the changes whose
    /// membership or views differ (each one left flight, entered it, or moved between views):
    /// their facts and writes, the liveness of every write on the blocks they write (before and
    /// after), and those blocks' index entries, as [`Writes::build`] over `set` computes them.
    /// Every other change keeps its facts and writes. Its cost follows the changed changes'
    /// writes, not the size of the set (plan M2e2: a view op's moves come from its delta).
    pub(crate) fn with_changes(
        &self,
        st: &ReadState,
        set: &InflightSet,
        changed: &BTreeSet<Hash>,
    ) -> Result<Writes, RdyError> {
        let pack = st.pack();
        let min_words = pack.duplicate_text_min_words();
        let mut w = self.clone();
        // the blocks whose writes move: every block a changed change writes, before and after
        let mut blocks: BTreeSet<BlockId> = BTreeSet::new();
        // a changed change still in flight: its writes, by block (base, version, block). One
        // that was in flight keeps its writes and facts but its views (no store read); a new
        // one is read
        type NewWrite = (Hash, Option<Hash>, Option<Hash>, Option<Arc<Block>>);
        let mut mine: BTreeMap<BlockId, Vec<NewWrite>> = BTreeMap::new();
        let mut still: Vec<Hash> = vec![];
        for c in changed {
            let old = w.changes.remove(c);
            let old_writes = w.by_change.remove(c);
            if let Some(f) = &old {
                blocks.extend(f.blocks.iter().cloned());
            }
            let Some(views) = set.views_of.get(c) else {
                continue;
            };
            still.push(*c);
            match (old, old_writes) {
                (Some(f), Some(ws)) => {
                    for x in ws {
                        mine.entry(x.block.clone()).or_default().push((
                            *c,
                            x.base,
                            x.version,
                            x.new.clone(),
                        ));
                    }
                    w.changes.insert(
                        *c,
                        ChangeFacts {
                            views: views.clone(),
                            ..f
                        },
                    );
                }
                _ => {
                    STEP_READS.with(|n| n.set(n.get() + 1));
                    let read = st.reader().change(c)?;
                    let own = writes_of(&read);
                    for (b, (base, new)) in &own {
                        blocks.insert(b.clone());
                        mine.entry(b.clone()).or_default().push((
                            *c,
                            *base,
                            new.as_ref().map(Block::version_hash),
                            new.clone().map(Arc::new),
                        ));
                    }
                    w.changes.insert(
                        *c,
                        ChangeFacts {
                            id: *c,
                            deps: read.deps.clone(),
                            actor: read.provenance.actor.clone(),
                            run: read.provenance.run.clone(),
                            justification: read.justification.clone(),
                            views: views.clone(),
                            blocks: own.keys().cloned().collect(),
                            at_ms: read.provenance.at_ms,
                        },
                    );
                }
            }
        }
        let mut touched = IndexKeys::default();
        let mut own: BTreeMap<Hash, Vec<Arc<Write>>> = BTreeMap::new();
        for b in &blocks {
            let before = w.by_block.get(b).cloned().unwrap_or_default();
            // the old live writes on b leave the indexes: only the keys they were filed under,
            // so the cost follows b's writes, not every block walked before it
            let mut old = IndexKeys::default();
            for x in before.iter().filter(|x| x.live) {
                old.add(pack, min_words, x);
            }
            w.unindex_block(&old, b);
            touched.extend(old);
            // the writes on b: the unchanged changes' (kept) and the changed changes' still in
            // flight (live is recomputed below)
            let mut writes: Vec<Arc<Write>> = before
                .into_iter()
                .filter(|x| !changed.contains(&x.change))
                .collect();
            for (c, base, version, new) in mine.remove(b).unwrap_or_default() {
                writes.push(Arc::new(Write {
                    change: c,
                    block: b.clone(),
                    base,
                    version,
                    new,
                    live: true,
                }));
            }
            writes.sort_by_key(|x| x.change);
            // the liveness of every write on b, from the changes that write b
            let writers: Vec<Hash> = writes.iter().map(|x| x.change).collect();
            let mut next = Vec::with_capacity(writes.len());
            for x in &writes {
                let views = w
                    .changes
                    .get(&x.change)
                    .map(|f| f.views.as_slice())
                    .unwrap_or(&[]);
                let gone: BTreeSet<&str> = writers
                    .iter()
                    .filter(|r| **r != x.change)
                    .filter_map(|r| w.changes.get(r))
                    .filter(|f| f.deps.contains(&x.change))
                    .flat_map(|f| f.views.iter().map(String::as_str))
                    .collect();
                let live = views.iter().any(|v| !gone.contains(v.as_str()));
                let y = if live == x.live {
                    Arc::clone(x)
                } else {
                    Arc::new(Write {
                        live,
                        ..(**x).clone()
                    })
                };
                next.push(y);
            }
            for y in &next {
                if y.live {
                    touched.add(pack, min_words, y);
                    w.index_live(pack, min_words, y);
                }
                if changed.contains(&y.change) {
                    own.entry(y.change).or_default().push(Arc::clone(y));
                } else if let Some(list) = w.by_change.get_mut(&y.change)
                    && let Some(slot) = list.iter_mut().find(|z| z.block == *b)
                {
                    *slot = Arc::clone(y);
                }
            }
            if next.is_empty() {
                w.by_block.remove(b);
            } else {
                w.by_block.insert(b.clone(), next);
            }
        }
        // a changed change's writes, by block (the blocks were walked in order)
        for c in still {
            w.by_change.insert(c, own.remove(&c).unwrap_or_default());
        }
        w.sort_index(&touched);
        Ok(w)
    }

    /// Test hook: whether these writes and `other` hold the same writes, facts and indexes (a
    /// carry's writes against a build's).
    #[doc(hidden)]
    pub fn same_as(&self, other: &Writes) -> bool {
        self.by_block == other.by_block
            && self.by_change == other.by_change
            && self.changes == other.changes
            && self.named == other.named
            && self.texted == other.texted
            && self.superseding == other.superseding
            && self.retiring == other.retiring
            && self.pointing == other.pointing
    }

    /// Removes every entry of a write on `b` from the index entries `keys` names.
    fn unindex_block(&mut self, keys: &IndexKeys, b: &BlockId) {
        for k in &keys.names {
            retain_key(&mut self.named, k, |x| &x.block != b);
        }
        for k in &keys.texts {
            retain_key(&mut self.texted, k, |x| &x.block != b);
        }
        for k in &keys.targets {
            retain_key(&mut self.superseding, k, |(x, _)| &x.block != b);
        }
        for k in &keys.retired {
            retain_key(&mut self.retiring, k, |x| &x.block != b);
        }
        for k in &keys.pointed {
            retain_key(&mut self.pointing, k, |(x, _)| &x.block != b);
        }
    }

    /// Orders the index entries `keys` names as a build does: by change, then block (a stable
    /// sort keeps one write's edges in their order).
    fn sort_index(&mut self, keys: &IndexKeys) {
        fn order(x: &Write, y: &Write) -> std::cmp::Ordering {
            (x.change, &x.block).cmp(&(y.change, &y.block))
        }
        for k in &keys.names {
            if let Some(v) = self.named.get_mut(k) {
                v.sort_by(|x, y| order(x, y));
            }
        }
        for k in &keys.texts {
            if let Some(v) = self.texted.get_mut(k) {
                v.sort_by(|x, y| order(x, y));
            }
        }
        for k in &keys.targets {
            if let Some(v) = self.superseding.get_mut(k) {
                v.sort_by(|(x, _), (y, _)| order(x, y));
            }
        }
        for k in &keys.retired {
            if let Some(v) = self.retiring.get_mut(k) {
                v.sort_by(|x, y| order(x, y));
            }
        }
        for k in &keys.pointed {
            if let Some(v) = self.pointing.get_mut(k) {
                v.sort_by(|(x, _), (y, _)| order(x, y));
            }
        }
    }

    /// Adds live write `w` to the name, text, supersede and reference indexes (`IndexKeys::add`
    /// names the same keys).
    fn index_live(&mut self, pack: &Pack, min_words: usize, w: &Arc<Write>) {
        let Some(b) = w.new.as_deref() else {
            return;
        };
        for k in name_keys_of(pack, b) {
            self.named.entry(k).or_default().push(Arc::clone(w));
        }
        if let Some(h) = text_key(pack, b, min_words) {
            self.texted.entry(h).or_default().push(Arc::clone(w));
        }
        if b.block_type == decision::DECISION {
            for l in b.links.get(decision::SUPERSEDES).into_iter().flatten() {
                self.superseding
                    .entry(l.target.clone())
                    .or_default()
                    .push((Arc::clone(w), l.part.clone()));
            }
            for t in retired_by(b) {
                let list = self.retiring.entry(t).or_default();
                if !list.iter().any(|x| Arc::ptr_eq(x, w)) {
                    list.push(Arc::clone(w));
                }
            }
        }
        for e in edges_of(b) {
            if premise_edge(&e) || pointing_edge(&e) {
                self.pointing
                    .entry(e.to.clone())
                    .or_default()
                    .push((Arc::clone(w), e));
            }
        }
    }

    /// Every write, live or not, by block, then change.
    pub fn all(&self) -> impl Iterator<Item = &Arc<Write>> {
        self.by_block.values().flatten()
    }

    /// Every live write, by block, then change.
    pub fn live(&self) -> impl Iterator<Item = &Arc<Write>> {
        self.by_block.values().flatten().filter(|w| w.live)
    }

    /// The live writes with a block that `m` does not hold at their version: a conflicted block
    /// (two live writes, one kept), a block a later change in another view overwrote, or a write
    /// the materialization does not hold. Their text is in no index built from `m`. Reads no text.
    pub fn unmaterialized(&self, m: &Materialized) -> Vec<Arc<Write>> {
        self.live()
            .filter(|w| w.new.is_some() && m.version_of(&w.block) != w.version)
            .cloned()
            .collect()
    }

    /// Every block some write (live or not) writes, by id.
    pub fn blocks(&self) -> impl Iterator<Item = &BlockId> {
        self.by_block.keys()
    }

    /// Every write on `b`, live or not, by change, without a copy.
    pub fn on(&self, b: &BlockId) -> &[Arc<Write>] {
        self.by_block.get(b).map_or(&[][..], Vec::as_slice)
    }

    /// The version text cache restatement drift reads through.
    pub fn texts(&self) -> &TextCache {
        &self.texts
    }

    /// The live writes on `b`, by change.
    pub fn live_on(&self, b: &BlockId) -> Vec<Arc<Write>> {
        self.all_on(b).into_iter().filter(|w| w.live).collect()
    }

    /// Every write on `b`, live or not, by change.
    pub fn all_on(&self, b: &BlockId) -> Vec<Arc<Write>> {
        self.by_block.get(b).cloned().unwrap_or_default()
    }

    /// Every write of change `c`, live or not, by block.
    pub fn of_change(&self, c: &Hash) -> Vec<Arc<Write>> {
        self.by_change.get(c).cloned().unwrap_or_default()
    }

    /// What the detectors read about in-flight change `c`.
    pub fn change(&self, c: &Hash) -> Option<&ChangeFacts> {
        self.changes.get(c)
    }

    /// Every in-flight change, by id.
    pub fn changes(&self) -> impl Iterator<Item = &ChangeFacts> {
        self.changes.values()
    }

    /// Whether some view of change `c` holds no write of block `b` (live or not): in that view,
    /// `b` is canon's. False for a change that is not in flight.
    pub fn untouched_in_a_view_of(&self, c: &Hash, b: &BlockId) -> bool {
        let Some(f) = self.changes.get(c) else {
            return false;
        };
        let on = self.on(b);
        f.views.iter().any(|v| {
            !on.iter().any(|w| {
                self.changes
                    .get(&w.change)
                    .is_some_and(|g| g.views.contains(v))
            })
        })
    }

    /// Whether write `w` is current in open view `v`: `v` holds its change, and no other change
    /// that `v` holds writes the same block and lists `w`'s change in its deps (the rule
    /// [`Writes::build`] reads for liveness, here in one view).
    pub fn current_in(&self, w: &Write, v: &str) -> bool {
        let in_v = |c: &Hash| {
            self.changes
                .get(c)
                .is_some_and(|f| f.views.iter().any(|x| x == v))
        };
        in_v(&w.change)
            && !self.on(&w.block).iter().any(|o| {
                o.change != w.change
                    && in_v(&o.change)
                    && self
                        .changes
                        .get(&o.change)
                        .is_some_and(|f| f.deps.contains(&w.change))
            })
    }

    /// The writes on `b` current in open view `v` ([`Writes::current_in`]), by change: none when
    /// no change that `v` holds writes `b`.
    pub fn current_on(&self, b: &BlockId, v: &str) -> Vec<Arc<Write>> {
        self.on(b)
            .iter()
            .filter(|w| self.current_in(w, v))
            .cloned()
            .collect()
    }

    /// The base the content of write `w` starts from, for a check of what `w` adds: `w`'s base,
    /// followed back through each write on `w`'s block that wrote that base, of a change the
    /// later change lists in its deps, while the later write changes only pin values of that
    /// write's block ([`pin_values_only`]); never one change twice. Such a write (the pin
    /// refresh propose adds, D-XF2HP) writes no content, so it neither adds nor resolves a
    /// reference: a tension of the write before it stays a tension of the version.
    pub fn content_base(&self, w: &Write) -> Option<Hash> {
        let (mut base, mut new, mut at) = (w.base, w.new.as_deref(), w.change);
        let mut used = BTreeSet::from([w.change]);
        while let Some(x) = self.on(&w.block).iter().find(|x| {
            base.is_some()
                && x.version == base
                && !used.contains(&x.change)
                && self
                    .changes
                    .get(&at)
                    .is_some_and(|f| f.deps.contains(&x.change))
                && matches!((x.new.as_deref(), new), (Some(o), Some(n)) if pin_values_only(o, n))
        }) {
            used.insert(x.change);
            base = x.base;
            new = x.new.as_deref();
            at = x.change;
        }
        base
    }

    /// Whether changes `a` and `b` share an open view.
    pub fn common_view(&self, a: &Hash, b: &Hash) -> bool {
        match (self.changes.get(a), self.changes.get(b)) {
            (Some(x), Some(y)) => x.views.iter().any(|v| y.views.contains(v)),
            _ => false,
        }
    }

    /// The blocks of the live writes that define a name.
    pub fn named_ids(&self) -> impl Iterator<Item = &BlockId> {
        self.named.values().flatten().map(|w| &w.block)
    }

    /// The live writes whose block has name key `key` ([`name_keys_of`]).
    pub fn named(&self, key: &str) -> Vec<Arc<Write>> {
        self.named.get(key).cloned().unwrap_or_default()
    }

    /// The live writes whose normative block's text normalizes to `h` ([`normalize_text`]).
    pub fn texted(&self, h: &Hash) -> Vec<Arc<Write>> {
        self.texted.get(h).cloned().unwrap_or_default()
    }

    /// The live decision writes that supersede `t`, each with the part it names.
    pub fn superseding(&self, t: &BlockId) -> Vec<Superseding> {
        self.superseding.get(t).cloned().unwrap_or_default()
    }

    /// The live decision writes that supersede or revoke `t`, each once, by change.
    pub fn retiring(&self, t: &BlockId) -> Vec<Arc<Write>> {
        self.retiring.get(t).cloned().unwrap_or_default()
    }

    /// The live writes whose block has a pointing or premise edge to `x`, with that edge.
    pub fn pointing_at(&self, x: &BlockId) -> Vec<(Arc<Write>, Edge)> {
        self.pointing.get(x).cloned().unwrap_or_default()
    }
}

/// One change's writes, one per block: the first op's base, the last op's block.
fn writes_of(change: &Change) -> ChangeWrites {
    let mut blocks = ChangeWrites::new();
    for op in &change.ops {
        let new = match op {
            Op::Create { block } | Op::Update { block, .. } => Some(block.clone()),
            Op::Delete { .. } => None,
        };
        blocks
            .entry(op.block_id().clone())
            .and_modify(|w| w.1 = new.clone())
            .or_insert((op.base(), new));
    }
    blocks
}

/// Whether `new` is `old` with only the values of its local pins changed: the same targets, and
/// the same id, type, parent, order, fields, body, links and foreign parts. A redacted version's
/// removed parts are unknown, so it is never one.
pub(crate) fn pin_values_only(old: &Block, new: &Block) -> bool {
    old.read_identity.is_none()
        && new.read_identity.is_none()
        && old.id == new.id
        && old.block_type == new.block_type
        && old.parent == new.parent
        && old.order == new.order
        && old.body == new.body
        && old.fields == new.fields
        && old.links == new.links
        && old.foreign == new.foreign
        && old.pins.keys().eq(new.pins.keys())
}

/// The blocks decision `b` supersedes or revokes (none for another block type), each once.
pub fn retired_by(b: &Block) -> BTreeSet<BlockId> {
    if b.block_type != decision::DECISION {
        return BTreeSet::new();
    }
    [decision::SUPERSEDES, decision::REVOKES]
        .into_iter()
        .flat_map(|k| b.links.get(k).into_iter().flatten())
        .map(|l| l.target.clone())
        .collect()
}

thread_local! {
    /// This thread's count of index keys walked to unfile old writes (`retain_key`).
    static UNFILED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// This thread's count of changes `Writes::with_changes` read from the store.
    static STEP_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// This thread's count of changes a view op's carry read from the store to update its writes:
/// only a change that entered flight is read. A test reads the difference over a call.
#[doc(hidden)]
pub fn step_change_reads() -> u64 {
    STEP_READS.with(std::cell::Cell::get)
}

thread_local! {
    /// This thread's count of held-source sets a detection run built (one per judged view).
    static HELD_SOURCE_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// This thread's count of held-source sets detection runs built: one per judged view and run
/// ([`DetectCx::held_sources`]). A test reads the difference over a call.
#[doc(hidden)]
pub fn held_source_builds() -> u64 {
    HELD_SOURCE_BUILDS.with(std::cell::Cell::get)
}

/// This thread's count of index keys the writes of a carry walked to unfile an old write. A
/// test reads the difference over a write to check that the cost follows the blocks written.
#[doc(hidden)]
pub fn unfiled_keys() -> u64 {
    UNFILED.with(std::cell::Cell::get)
}

/// Keeps the entries of `map[k]` that `keep` accepts; a key left with none is removed.
fn retain_key<K: Ord + Clone, T: Clone>(
    map: &mut OrdMap<K, Vec<T>>,
    k: &K,
    keep: impl Fn(&T) -> bool,
) {
    UNFILED.with(|c| c.set(c.get() + 1));
    let empty = match map.get_mut(k) {
        Some(v) => {
            v.retain(|x| keep(x));
            v.is_empty()
        }
        None => false,
    };
    if empty {
        map.remove(k);
    }
}

/// The index keys some live writes are filed under.
#[derive(Default)]
struct IndexKeys {
    names: BTreeSet<String>,
    texts: BTreeSet<Hash>,
    targets: BTreeSet<BlockId>,
    retired: BTreeSet<BlockId>,
    pointed: BTreeSet<BlockId>,
}

impl IndexKeys {
    /// Adds every key of `other`.
    fn extend(&mut self, other: IndexKeys) {
        self.names.extend(other.names);
        self.texts.extend(other.texts);
        self.targets.extend(other.targets);
        self.retired.extend(other.retired);
        self.pointed.extend(other.pointed);
    }

    /// Adds the keys `index_live` files live write `w` under (keep the two in step).
    fn add(&mut self, pack: &Pack, min_words: usize, w: &Write) {
        let Some(b) = w.new.as_deref() else {
            return;
        };
        self.names.extend(name_keys_of(pack, b));
        if let Some(h) = text_key(pack, b, min_words) {
            self.texts.insert(h);
        }
        if b.block_type == decision::DECISION {
            for l in b.links.get(decision::SUPERSEDES).into_iter().flatten() {
                self.targets.insert(l.target.clone());
            }
            self.retired.extend(retired_by(b));
        }
        for e in edges_of(b) {
            if premise_edge(&e) || pointing_edge(&e) {
                self.pointed.insert(e.to.clone());
            }
        }
    }
}

/// Canon's names, normative texts and supersedes, built once per canon build, and canon's
/// shingle index (restatement drift), built on first read.
#[derive(Clone, Debug, Default)]
pub struct CanonIndex {
    /// Blocks that define a name, by each of their name keys ([`name_keys_of`]).
    pub names: BTreeMap<String, Vec<BlockId>>,
    /// Normative blocks, by normalized text.
    pub texts: BTreeMap<Hash, Vec<BlockId>>,
    /// For each target, the canon decisions that supersede it (with the part) and whose canon
    /// status is neither rejected, superseded nor revoked.
    pub supersedes: BTreeMap<BlockId, Vec<(BlockId, Option<String>)>>,
    /// The blocks that take part in restatement drift, by shingle; lazy (see
    /// [`DetectCx::canon_shingles`]).
    shingles: OnceLock<Arc<ShingleIndex>>,
}

impl CanonIndex {
    /// The index of canon's materialization `m`, whose graph is `g`.
    pub(crate) fn build(pack: &Pack, m: &Materialized, g: &Graph) -> CanonIndex {
        let min_words = pack.duplicate_text_min_words();
        let mut ix = CanonIndex::default();
        for b in m.iter() {
            for k in name_keys_of(pack, b) {
                ix.names.entry(k).or_default().push(b.id.clone());
            }
            if let Some(h) = text_key(pack, b, min_words) {
                ix.texts.entry(h).or_default().push(b.id.clone());
            }
            if b.block_type == decision::DECISION
                && !matches!(
                    g.status(&b.id),
                    Some(
                        DerivedStatus::Rejected
                            | DerivedStatus::Superseded { .. }
                            | DerivedStatus::Revoked { .. }
                    )
                )
            {
                for l in b.links.get(decision::SUPERSEDES).into_iter().flatten() {
                    ix.supersedes
                        .entry(l.target.clone())
                        .or_default()
                        .push((b.id.clone(), l.part.clone()));
                }
            }
        }
        ix
    }
}

/// Canon's index in `st`, memoised in canon's build.
pub(crate) fn canon_index_of(st: &ReadState) -> Result<Arc<CanonIndex>, RdyError> {
    canon_index_in(st, &Scope::Canon)
}

/// The index of the canon `scope` reads (canon, or canon as of a landing), memoised in that
/// scope's build.
pub(crate) fn canon_index_in(st: &ReadState, scope: &Scope) -> Result<Arc<CanonIndex>, RdyError> {
    let built = st.built(scope)?;
    if let Some(ix) = built.tension_index.get() {
        return Ok(Arc::clone(ix));
    }
    let g = st.graph(scope)?;
    Ok(Arc::clone(built.tension_index.get_or_init(|| {
        Arc::new(CanonIndex::build(st.pack(), &built.m, &g))
    })))
}

/// Whether `b` is normative content: its type has the `normative` trait, or it is a `table`
/// marked `normative: true`.
pub(crate) fn is_normative(pack: &Pack, b: &Block) -> bool {
    has_trait(pack, b, Trait::Normative)
        || (b.block_type == "table" && b.fields.get("normative") == Some(&FieldValue::Bool(true)))
}

/// The normative text duplicates compare for `b`: a decision's `statement` (never its body,
/// founder ruling 2026-10-08: register boilerplate in bodies is not a duplicate), any other
/// normative block's body; `None` for a block that is not normative or a decision without a
/// statement.
fn duplicate_text<'b>(pack: &Pack, b: &'b Block) -> Option<&'b str> {
    if b.block_type == decision::DECISION {
        return b.field_str("statement");
    }
    is_normative(pack, b).then_some(b.body.as_str())
}

/// The text key `b` is grouped under: [`normalize_text`] of its [`duplicate_text`].
pub(crate) fn text_key(pack: &Pack, b: &Block, min_words: usize) -> Option<Hash> {
    normalize_text(duplicate_text(pack, b)?, min_words)
}

/// Whether `b` can take part in a duplicate-definition group in some version of its text or
/// name: it defines a name, or it has text the duplicate check reads ([`duplicate_text`]),
/// whatever that text's length. A block that is not can never be a duplicate partner.
pub(crate) fn duplicate_eligible(pack: &Pack, b: &Block) -> bool {
    defines(pack, b) || duplicate_text(pack, b).is_some()
}

/// The name keys duplicate definitions group `b` under (D-JDW8A, O4): when it defines a name,
/// the [`name_keys`] of its name and of each of its at most
/// [`MAX_ALIASES`](rdy_model::entity::MAX_ALIASES) aliases, sorted,
/// each once; never its `key`. Empty for a block that defines no name.
pub fn name_keys_of(pack: &Pack, b: &Block) -> Vec<String> {
    let Some(name) = b.field_str("name").filter(|_| defines(pack, b)) else {
        return vec![];
    };
    let mut out: BTreeSet<String> = name_keys(name).into_iter().map(|k| k.0).collect();
    for a in aliases(b) {
        out.extend(name_keys(a).into_iter().map(|k| k.0));
    }
    out.into_iter().collect()
}

/// Whether `b` defines a name: its type has the `defines` trait and it has a string `name`.
fn defines(pack: &Pack, b: &Block) -> bool {
    has_trait(pack, b, Trait::Defines) && b.field_str("name").is_some()
}

/// Whether `b`'s type has trait `t` in `pack`.
pub(crate) fn has_trait(pack: &Pack, b: &Block, t: Trait) -> bool {
    pack.block_types
        .get(&b.block_type)
        .is_some_and(|d| d.traits.contains(&t))
}

/// A landing run's canon-to-be: its materialization and graph, and the blocks its ops touch (the
/// lexicon of that canon is canon's with those blocks swapped).
#[derive(Clone)]
struct Landing {
    m: Arc<Materialized>,
    g: Arc<Graph>,
    touched: BTreeSet<BlockId>,
}

/// What one detection run reads: the published state, the in-flight writes (none in the canon
/// scope) and canon's index.
pub struct DetectCx<'a> {
    pub st: &'a ReadState,
    pub writes: &'a Writes,
    canon: Arc<CanonIndex>,
    scope: DetectScope,
    /// A landing's run (tgat1): the canon its landing set would give, read where the in-flight
    /// scope is read otherwise; in the canon scope ([`DetectCx::landed`]), read as canon.
    landing: Option<Landing>,
    /// The canon this run reads as canon: the published canon, or, for a landing's run of a
    /// version on the canon it recorded, canon as of that landing (D-ME2HD).
    canon_scope: Scope,
    /// The entity lexicon of the scope this run reads (see [`DetectCx::lexicon`]); lazy.
    lexicon: OnceLock<Arc<Lexicon>>,
    /// The blocks this run's scope moved away from canon that may take part in restatement
    /// drift (see [`DetectCx::moved_blocks`]); lazy.
    moved: OnceLock<Arc<Vec<(BlockId, Hash)>>>,
    /// By judged view, the sources its changes cite that the view holds (see
    /// [`DetectCx::held_sources`]): built on first use, once per view, for this run only.
    held: RefCell<BTreeMap<String, Arc<BTreeSet<BlockId>>>>,
    /// A candidate's landing run (review fix L6/I7, see [`DetectCx::with_canon_groups`]).
    canon_groups: bool,
}

impl<'a> DetectCx<'a> {
    pub(crate) fn new(
        st: &'a ReadState,
        writes: &'a Writes,
        canon: Arc<CanonIndex>,
        scope: DetectScope,
    ) -> DetectCx<'a> {
        DetectCx {
            st,
            writes,
            canon,
            scope,
            landing: None,
            canon_scope: Scope::Canon,
            lexicon: OnceLock::new(),
            moved: OnceLock::new(),
            held: RefCell::default(),
            canon_groups: false,
        }
    }

    /// This landing run as a candidate's (review fix L6/I7): it also reports a group of canon
    /// blocks only that the canon the landing would give holds (a group that lost a written
    /// member keeps the rest), as a canon run of that canon would. Read by the group kinds
    /// whose canon form runs around seeds ([`super::Detector::canon_seeded`]).
    pub(crate) fn with_canon_groups(mut self) -> DetectCx<'a> {
        self.canon_groups = true;
        self
    }

    /// Whether this run reports groups of canon blocks only (see
    /// [`DetectCx::with_canon_groups`]): always in the canon scope.
    pub fn canon_groups(&self) -> bool {
        self.scope == DetectScope::Canon || self.canon_groups
    }

    /// An in-flight run over a landing set (tgat1): `writes` are that set's writes, and `m` and
    /// `g` the canon its landing would give, read in place of the in-flight scope; `touched` are
    /// the blocks the landing's ops write. `canon_scope` is the canon the landing applies to
    /// (`Scope::Canon`, or `Scope::At` a recorded canon), and `canon` its index.
    pub(crate) fn landing(
        st: &'a ReadState,
        writes: &'a Writes,
        canon: Arc<CanonIndex>,
        canon_scope: Scope,
        m: Arc<Materialized>,
        g: Arc<Graph>,
        touched: BTreeSet<BlockId>,
    ) -> DetectCx<'a> {
        DetectCx {
            landing: Some(Landing { m, g, touched }),
            canon_scope,
            ..DetectCx::new(st, writes, canon, DetectScope::Inflight)
        }
    }

    /// Review fix L6/I7: the canon-scope run over the canon this landing run's landing would
    /// give, with no in-flight write (`writes` is empty). Every canon form reads that canon as
    /// canon: its materialization, graph and lexicon, and an index built over it. So it finds
    /// the standing conditions of that canon, as a canon run after the landing finds them. With
    /// no landing, the canon-scope run over the canon this run reads.
    pub(crate) fn landed<'b>(&self, writes: &'b Writes) -> DetectCx<'b>
    where
        'a: 'b,
    {
        let (canon, landing) = match &self.landing {
            Some(l) => (
                Arc::new(CanonIndex::build(self.st.pack(), &l.m, &l.g)),
                Some(l.clone()),
            ),
            None => (Arc::clone(&self.canon), None),
        };
        DetectCx {
            landing,
            canon_scope: self.canon_scope.clone(),
            ..DetectCx::new(self.st, writes, canon, DetectScope::Canon)
        }
    }

    /// Whether this run reads the canon a landing would give as canon ([`DetectCx::landed`])
    /// and that landing writes `b`.
    pub fn landing_writes(&self, b: &BlockId) -> bool {
        self.scope == DetectScope::Canon
            && self.landing.as_ref().is_some_and(|l| l.touched.contains(b))
    }

    /// The head of the canon this run reads as canon (see [`DetectCx::canon_m`]).
    pub fn canon_head(&self) -> Option<Hash> {
        match &self.canon_scope {
            Scope::At(h) => Some(*h),
            _ => self.st.canon_head(),
        }
    }

    /// The entity lexicon of the materialization this run reads: canon's in the canon scope, the
    /// in-flight one in the in-flight scope (a landing's run, in either scope: that of the canon
    /// the landing would give). Memoised in this run, and read through the state's own lexicon
    /// where it has one.
    pub fn lexicon(&self) -> Result<Arc<Lexicon>, RdyError> {
        if let Some(l) = self.lexicon.get() {
            return Ok(Arc::clone(l));
        }
        let l = match (&self.landing, self.scope) {
            // carried like the landing graph: canon's lexicon with the touched blocks swapped
            (Some(l), _) => {
                let canon_m = self.canon_before_m()?;
                let canon_l = self.st.lexicon(&self.canon_scope)?;
                Arc::new(canon_l.with_changes(
                    l.touched.iter().filter_map(|b| canon_m.get(b)),
                    l.touched.iter().filter_map(|b| l.m.get(b)),
                ))
            }
            (None, DetectScope::Canon) => self.st.lexicon(&self.canon_scope)?,
            (None, DetectScope::Inflight) => self.st.lexicon(&Scope::Inflight)?,
        };
        Ok(Arc::clone(self.lexicon.get_or_init(|| l)))
    }

    /// The definitions that are deprecated in the scope this run reads, by id. Found through the
    /// names index (canon's and the live writes'), so no text is read and the cost follows the
    /// number of definitions, not of blocks.
    pub fn deprecated_definitions(&self) -> Result<Vec<Block>, RdyError> {
        let m = self.current_m()?;
        let ids: BTreeSet<&BlockId> = self
            .canon
            .names
            .values()
            .flatten()
            .chain(self.writes.named_ids())
            .collect();
        let mut out = vec![];
        for id in ids {
            if let Some(b) = m.get(id)
                && self.defines(b)
                && self.deprecated(id)?
            {
                out.push(b.clone());
            }
        }
        Ok(out)
    }

    /// Canon's shingle index (restatement drift): every canon block that takes part, by
    /// shingle. Built on first read and kept in canon's index, so once per canon build.
    pub fn canon_shingles(&self) -> Result<Arc<ShingleIndex>, RdyError> {
        if let Some(ix) = self.canon.shingles.get() {
            return Ok(Arc::clone(ix));
        }
        let m = self.canon_m()?;
        let texts = self.writes.texts();
        Ok(Arc::clone(self.canon.shingles.get_or_init(|| {
            Arc::new(ShingleIndex::of(self.st.pack(), m.iter(), |b| {
                m.version_of(&b.id).and_then(|v| texts.get(&v))
            }))
        })))
    }

    /// Canon's shingle index when it is already built (no build).
    pub fn canon_shingles_if_built(&self) -> Option<Arc<ShingleIndex>> {
        self.canon.shingles.get().cloned()
    }

    /// Sets canon's shingle index to `ix`, one equal to the one [`DetectCx::canon_shingles`]
    /// would build (a landing's carry, [`super::drift::carry_shingles`]), when it is not built
    /// yet; a built one stays.
    pub(crate) fn seed_canon_shingles(&self, ix: Arc<ShingleIndex>) {
        let _ = self.canon.shingles.set(ix);
    }

    /// The blocks this run's scope moved away from canon whose type takes part in restatement
    /// drift, with their version there: every block a write of the run writes whose version in
    /// the scope's materialization is not canon's (every such block has a write in this run).
    /// Reads no text. Empty in the canon scope; built on first read in this run.
    pub fn moved_blocks(&self) -> Result<Arc<Vec<(BlockId, Hash)>>, RdyError> {
        if let Some(v) = self.moved.get() {
            return Ok(Arc::clone(v));
        }
        let mut moved = vec![];
        if self.scope == DetectScope::Inflight {
            let m = self.inflight_m()?;
            let canon = self.canon_m()?;
            let pack = self.st.pack();
            for b in self.writes.blocks() {
                if let Some(v) = m.version_of(b)
                    && Some(v) != canon.version_of(b)
                    && m.get(b).is_some_and(|block| restating_type(pack, block))
                {
                    moved.push((b.clone(), v));
                }
            }
        }
        Ok(Arc::clone(self.moved.get_or_init(|| Arc::new(moved))))
    }

    /// rf10 (D-4WC6R): the sources the changes of `view` cite in a `Reflects` that `view` holds,
    /// as a block of type `source`. The judged state is the view's materialization, or, in a
    /// landing's run, the canon the landing would give (its changes are one view). Built once
    /// per view on first use and kept for this run only, so a later run reads a later state.
    pub fn held_sources(&self, view: &str) -> Result<Arc<BTreeSet<BlockId>>, RdyError> {
        if let Some(h) = self.held.borrow().get(view) {
            return Ok(Arc::clone(h));
        }
        let m = match (&self.landing, self.scope) {
            (Some(l), DetectScope::Inflight) => Arc::clone(&l.m),
            (None, DetectScope::Inflight) => {
                self.st.materialized(&Scope::View(view.to_string()))?
            }
            (_, DetectScope::Canon) => self.canon_m()?,
        };
        let held: BTreeSet<BlockId> = self
            .writes
            .changes()
            .filter(|f| f.views.iter().any(|v| v == view))
            .filter_map(|f| match &f.justification {
                Some(Justification::Reflects { sources, .. }) => Some(sources),
                _ => None,
            })
            .flatten()
            .filter(|id| {
                m.get(id)
                    .is_some_and(|b| b.block_type == supporting::SOURCE)
            })
            .cloned()
            .collect();
        HELD_SOURCE_BUILDS.with(|n| n.set(n.get() + 1));
        let held = Arc::new(held);
        self.held
            .borrow_mut()
            .insert(view.to_string(), Arc::clone(&held));
        Ok(held)
    }

    /// rf10 (D-4WC6R, D-ZWT4H): whether justification `j` justifies the blocks its change writes
    /// in `view`. None never does; implements and editorial do by their presence; reflects does
    /// when it cites a source or sets `code`, and `view` holds every source it cites
    /// ([`DetectCx::held_sources`]). A missing source makes the whole of it fail, `code`
    /// included. Only presence and type are judged, never what the source says.
    pub fn justifies(&self, j: Option<&Justification>, view: &str) -> Result<bool, RdyError> {
        Ok(match j {
            None => false,
            Some(Justification::Implements(_) | Justification::Editorial { .. }) => true,
            Some(Justification::Reflects { sources, code }) => {
                if sources.is_empty() {
                    *code
                } else {
                    let held = self.held_sources(view)?;
                    sources.iter().all(|s| held.contains(s))
                }
            }
        })
    }

    /// The scope this run detects in.
    pub fn scope(&self) -> DetectScope {
        self.scope
    }

    /// Canon's index.
    pub fn canon_index(&self) -> &CanonIndex {
        &self.canon
    }

    /// The canon this run reads as canon: the published canon, or a landing's recorded canon;
    /// in a run over the canon a landing would give ([`DetectCx::landed`]), that canon.
    pub fn canon_m(&self) -> Result<Arc<Materialized>, RdyError> {
        match (&self.landing, self.scope) {
            (Some(l), DetectScope::Canon) => Ok(Arc::clone(&l.m)),
            _ => self.canon_before_m(),
        }
    }

    /// The canon a landing of this run applies to: the published canon, or a landing's
    /// recorded canon. Outside a run over the canon a landing would give, [`DetectCx::canon_m`].
    pub fn canon_before_m(&self) -> Result<Arc<Materialized>, RdyError> {
        self.st.materialized(&self.canon_scope)
    }

    /// The in-flight materialization (a landing's run: the canon its landing would give). In the
    /// canon scope, canon's: the canon part is memoised per canon build, so a canon-scope run
    /// never reads in-flight data.
    pub fn inflight_m(&self) -> Result<Arc<Materialized>, RdyError> {
        match (&self.landing, self.scope) {
            (_, DetectScope::Canon) => self.canon_m(),
            (Some(l), DetectScope::Inflight) => Ok(Arc::clone(&l.m)),
            (None, DetectScope::Inflight) => self.st.materialized(&Scope::Inflight),
        }
    }

    /// The graph of [`DetectCx::canon_m`].
    pub fn canon_graph(&self) -> Result<Arc<Graph>, RdyError> {
        match (&self.landing, self.scope) {
            (Some(l), DetectScope::Canon) => Ok(Arc::clone(&l.g)),
            _ => self.st.graph(&self.canon_scope),
        }
    }

    /// The in-flight graph (a landing's run: the graph of the canon its landing would give). In
    /// the canon scope, canon's (see [`DetectCx::inflight_m`]).
    pub fn inflight_graph(&self) -> Result<Arc<Graph>, RdyError> {
        match (&self.landing, self.scope) {
            (_, DetectScope::Canon) => self.canon_graph(),
            (Some(l), DetectScope::Inflight) => Ok(Arc::clone(&l.g)),
            (None, DetectScope::Inflight) => self.st.graph(&Scope::Inflight),
        }
    }

    /// The materialization `stable`, `deprecated` and `areas_of` read: the in-flight one, or
    /// canon's in the canon scope.
    fn current_m(&self) -> Result<Arc<Materialized>, RdyError> {
        self.inflight_m()
    }

    /// The graph of [`DetectCx::current_m`].
    fn current_graph(&self) -> Result<Arc<Graph>, RdyError> {
        self.inflight_graph()
    }

    /// The content hash of `b` as a vkey hashes it: [`Block::content_hash_with`] the tracking
    /// fields, so derived fields (a decision's `status`, `decided_at`), pins and tracking fields
    /// are left out.
    pub fn content_of(&self, b: &Block) -> Hash {
        b.content_hash_with(self.st.reader().tracking())
    }

    /// The involved item for write `w`: its change's side, the version it writes and that
    /// block's content.
    pub fn of_write(&self, w: &Write) -> Involved {
        Involved {
            side: SideRef::Change(w.change),
            block: w.block.clone(),
            version: w.version,
            content: w.new.as_deref().map(|b| self.content_of(b)),
        }
    }

    /// The involved item for `block` at `version` on `side`, with that version's content: from
    /// the side's write when the side is a change, else from the materialized scope that holds
    /// that version, else read from the store. An intent side's content is its version; an
    /// absent version has none.
    pub fn involved(
        &self,
        side: SideRef,
        block: &BlockId,
        version: Option<Hash>,
    ) -> Result<Involved, RdyError> {
        let content = match (&side, version) {
            (_, None) => None,
            (SideRef::Intent { .. }, v) => v,
            (_, Some(v)) => Some(self.content_at(&side, block, &v)?),
        };
        Ok(Involved {
            side,
            block: block.clone(),
            version,
            content,
        })
    }

    /// The content of `block`'s version `v` (see [`DetectCx::involved`]).
    fn content_at(&self, side: &SideRef, block: &BlockId, v: &Hash) -> Result<Hash, RdyError> {
        // the writes on the block, not the change's: a change that writes many blocks (an
        // import) must not be copied once per block it writes
        if let SideRef::Change(c) = side
            && let Some(b) = self
                .writes
                .on(block)
                .iter()
                .find(|w| &w.change == c && w.version.as_ref() == Some(v))
                .and_then(|w| w.new.clone())
        {
            return Ok(self.content_of(&b));
        }
        let mut scopes = vec![self.canon_m()?];
        if self.scope == DetectScope::Inflight {
            scopes.push(self.inflight_m()?);
        }
        for m in scopes {
            if m.version_of(block).as_ref() == Some(v)
                && let Some(b) = m.get(block)
            {
                return Ok(self.content_of(b));
            }
        }
        Ok(self.content_of(&self.st.reader().get_block(v)?))
    }

    /// Canon's side of `b` and its canon version: the landing that carried that version (of
    /// its producer), when known. `None` when canon has no `b`.
    pub fn canon_side(&self, b: &BlockId) -> Result<Option<(SideRef, Hash)>, RdyError> {
        let Some(v) = self.canon_m()?.version_of(b) else {
            return Ok(None);
        };
        let reader = self.st.reader();
        let landing = match reader.producer(&v)? {
            Some(c) => reader.landing_of(&c)?,
            None => None,
        };
        Ok(Some((SideRef::Canon { landing }, v)))
    }

    /// The side that holds `b`'s current version (in flight, or canon's in the canon scope) and
    /// that version (`None`: an in-flight delete). In flight: the live write of that version with
    /// the smallest change id, else any write of it (the smallest change id), else canon's side
    /// when canon has that version. A function of the in-flight writes, so two states with one
    /// change set name one side. `None` when `b` is absent and nothing deletes it.
    pub fn side_at(&self, b: &BlockId) -> Result<Option<(SideRef, Option<Hash>)>, RdyError> {
        if self.scope == DetectScope::Canon {
            return Ok(self.canon_side(b)?.map(|(s, v)| (s, Some(v))));
        }
        let v = self.inflight_m()?.version_of(b);
        // writes on a block are in change-id order
        if let Some(w) = self.writes.live_on(b).iter().find(|w| w.version == v) {
            return Ok(Some((SideRef::Change(w.change), v)));
        }
        if let Some(w) = self.writes.all_on(b).iter().find(|w| w.version == v) {
            return Ok(Some((SideRef::Change(w.change), v)));
        }
        let Some(v) = v else {
            return Ok(None);
        };
        match self.canon_side(b)? {
            Some((side, cv)) if cv == v => Ok(Some((side, Some(v)))),
            _ => Ok(Some((SideRef::Canon { landing: None }, Some(v)))),
        }
    }

    /// Whether `b`'s effective lifecycle is `stable` (in flight, falling back to canon's when
    /// `b` is absent there; canon's in the canon scope).
    pub fn stable(&self, b: &BlockId) -> Result<bool, RdyError> {
        let m = self.current_m()?;
        if m.get(b).is_some() {
            return Ok(effective_stable(&m, Some(b)));
        }
        self.stable_before(b)
    }

    /// Whether `b`'s effective lifecycle is `stable` in canon.
    pub fn stable_before(&self, b: &BlockId) -> Result<bool, RdyError> {
        Ok(effective_stable(&*self.canon_m()?, Some(b)))
    }

    /// Whether `b` is deprecated: its effective lifecycle is `deprecated`, or it is a decision
    /// wholly superseded or revoked (a partial supersede does not count). Read in flight, or in
    /// canon in the canon scope.
    pub fn deprecated(&self, b: &BlockId) -> Result<bool, RdyError> {
        let m = self.current_m()?;
        // the lifecycle half of the rule reads no graph
        if effective_lifecycle(&m, Some(b)).as_deref() == Some("deprecated") {
            return Ok(true);
        }
        Ok(is_deprecated(&m, &*self.current_graph()?, b))
    }

    /// Whether `b` is normative content (a `normative` type, or a `table` with `normative: true`).
    pub fn is_normative(&self, b: &Block) -> bool {
        is_normative(self.st.pack(), b)
    }

    /// The text key duplicates group `b` under (a decision's statement, any other normative
    /// block's body), or `None` when it has none or it is under the pack's word minimum.
    pub fn text_key(&self, b: &Block) -> Option<Hash> {
        text_key(self.st.pack(), b, self.st.pack().duplicate_text_min_words())
    }

    /// The text duplicates compare for `b` (a decision's statement, any other normative block's
    /// body), before normalization.
    pub fn duplicate_text<'b>(&self, b: &'b Block) -> Option<&'b str> {
        duplicate_text(self.st.pack(), b)
    }

    /// Whether `b` defines a name (a `defines` type with a string `name` field).
    pub fn defines(&self, b: &Block) -> bool {
        defines(self.st.pack(), b)
    }

    /// The pack areas of `b` (in flight, or in canon in the canon scope).
    pub fn areas_of(&self, b: &BlockId) -> Result<Vec<String>, RdyError> {
        if self.landing.is_none() {
            let scope = match self.scope {
                DetectScope::Inflight => Scope::Inflight,
                DetectScope::Canon => Scope::Canon,
            };
            return self.st.areas_of(&scope, b);
        }
        let m = self.current_m()?;
        match m.get(b) {
            Some(block) => Ok(self.st.areas_in(&m, block)),
            // the landing deletes b: canon's areas, or E_UNKNOWN_BLOCK
            None => self.st.areas_of(&self.canon_scope, b),
        }
    }
}

/// A text as normative-text duplicates compare it: lowercase, whitespace runs as one space,
/// trimmed. Names group by [`name_keys_of`] instead.
pub fn normalize_name(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// A normative text as duplicates compare it: the hash of its normalized form ([`normalize_name`]
/// applied to the body), or `None` when that has fewer than `min_words` words (an empty body
/// included).
pub fn normalize_text(s: &str, min_words: usize) -> Option<Hash> {
    let n = normalize_name(s);
    let words = n.split_whitespace().count();
    if words == 0 || words < min_words {
        return None;
    }
    Some(Hash::of(n.as_bytes()))
}

/// A premise edge: a reference, or a link in `SUSPECT_LINKS` other than `reflects`. A reflected
/// source is a suspect and impact edge, not a premise the tension detectors compare (rf3).
pub fn premise_edge(e: &Edge) -> bool {
    match &e.kind {
        EdgeKind::References => true,
        EdgeKind::Link(n) if n == "reflects" => false,
        EdgeKind::Link(n) => SUSPECT_LINKS.contains(&n.as_str()),
        EdgeKind::Contains => false,
    }
}

/// A pointing edge: a reference, or a link in `IMPACT_LINKS`.
pub fn pointing_edge(e: &Edge) -> bool {
    match &e.kind {
        EdgeKind::References => true,
        EdgeKind::Link(n) => IMPACT_LINKS.contains(&n.as_str()),
        EdgeKind::Contains => false,
    }
}

/// Whether `b` is deprecated in the state `m` and `g` describe: its effective lifecycle is
/// `deprecated`, or it is a decision wholly superseded or revoked (a partial supersede does not
/// count). The one rule the deprecated reference detector and coverage read (D-S46DE).
pub(crate) fn is_deprecated(m: &Materialized, g: &Graph, b: &BlockId) -> bool {
    effective_lifecycle(m, Some(b)).as_deref() == Some(DEPRECATED) || ended(g, b)
}

/// The lifecycle value that deprecates a block and what it holds.
pub(crate) const DEPRECATED: &str = "deprecated";

/// Whether decision `b` is superseded or revoked: the graph's half of [`is_deprecated`].
pub(crate) fn ended(g: &Graph, b: &BlockId) -> bool {
    matches!(
        g.status(b),
        Some(DerivedStatus::Superseded { .. } | DerivedStatus::Revoked { .. })
    )
}

#[cfg(feature = "qa-memory-census")]
mod census {
    use super::{CanonIndex, Write, Writes};
    use rdy_graph::census::*;
    use rdy_model::BlockId;
    use std::sync::Arc;

    fn write(v: &mut dyn Visit, w: &Arc<Write>) {
        if !arc(v, w) {
            return;
        }
        text(v, w.block.as_str());
        if let Some(b) = &w.new
            && arc(v, b)
        {
            block(v, b);
        }
    }

    fn writes(v: &mut dyn Visit, list: &Vec<Arc<Write>>) {
        if vec_room(v, list) {
            for w in list {
                write(v, w);
            }
        }
    }

    fn ids(v: &mut dyn Visit, list: &Vec<BlockId>) {
        if vec_room(v, list) {
            for id in list {
                text(v, id.as_str());
            }
        }
    }

    impl Writes {
        /// QA only: the writes and their indexes (not the drift texts, which the cache counts
        /// itself).
        pub(crate) fn census(&self, v: &mut dyn Visit) {
            ord_map(v, &self.by_block);
            for (id, list) in &self.by_block {
                text(v, id.as_str());
                writes(v, list);
            }
            ord_map(v, &self.by_change);
            for list in self.by_change.values() {
                writes(v, list);
            }
            ord_map(v, &self.changes);
            for facts in self.changes.values() {
                vec_room(v, &facts.deps);
                string(v, &facts.actor);
                opt_string(v, &facts.run);
                if vec_room(v, &facts.views) {
                    for name in &facts.views {
                        string(v, name);
                    }
                }
                ids(v, &facts.blocks);
            }
            ord_map(v, &self.named);
            for (k, list) in &self.named {
                string(v, k);
                writes(v, list);
            }
            ord_map(v, &self.texted);
            for list in self.texted.values() {
                writes(v, list);
            }
            ord_map(v, &self.superseding);
            for (id, list) in &self.superseding {
                text(v, id.as_str());
                if vec_room(v, list) {
                    for (w, part) in list {
                        write(v, w);
                        opt_string(v, part);
                    }
                }
            }
            ord_map(v, &self.retiring);
            for (id, list) in &self.retiring {
                text(v, id.as_str());
                writes(v, list);
            }
            ord_map(v, &self.pointing);
            for (id, list) in &self.pointing {
                text(v, id.as_str());
                if vec_room(v, list) {
                    for (w, e) in list {
                        write(v, w);
                        text(v, e.from.as_str());
                        text(v, e.to.as_str());
                        opt_string(v, &e.part);
                    }
                }
            }
        }
    }

    impl CanonIndex {
        /// QA only: canon's names, texts, supersedes and shingles.
        pub(crate) fn census(&self, v: &mut dyn Visit) {
            btree_map(v, &self.names);
            for (k, list) in &self.names {
                string(v, k);
                ids(v, list);
            }
            btree_map(v, &self.texts);
            for list in self.texts.values() {
                ids(v, list);
            }
            btree_map(v, &self.supersedes);
            for (target, list) in &self.supersedes {
                text(v, target.as_str());
                if vec_room(v, list) {
                    for (id, part) in list {
                        text(v, id.as_str());
                        opt_string(v, part);
                    }
                }
            }
            if let Some(ix) = self.shingles.get()
                && arc(v, ix)
            {
                ix.census(v);
            }
        }
    }
}

#[cfg(test)]
mod rf3_tests {
    use super::*;
    use rdy_model::BlockId;

    fn edge(kind: EdgeKind) -> Edge {
        Edge {
            from: BlockId::parse("n-AAAAA").unwrap(),
            to: BlockId::parse("n-BBBBB").unwrap(),
            kind,
            part: None,
            pin: None,
        }
    }

    #[test]
    fn rf3_reflects_is_not_a_premise_edge() {
        assert!(!premise_edge(&edge(EdgeKind::Link("reflects".into()))));
        assert!(premise_edge(&edge(EdgeKind::References)));
        for n in ["depends_on", "conditional_on", "implements", "decided_by"] {
            assert!(premise_edge(&edge(EdgeKind::Link(n.into()))), "{n}");
        }
        assert!(!premise_edge(&edge(EdgeKind::Contains)));
        for n in ["describes", "affects", "supersedes"] {
            assert!(!premise_edge(&edge(EdgeKind::Link(n.into()))), "{n}");
        }
    }
}
