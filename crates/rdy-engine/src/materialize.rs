use imbl::{OrdMap, OrdSet};
use rdy_model::redaction::CONTENT_REMOVED;
use rdy_model::{Block, BlockId, Hash, Op, StateSnapshot, tree};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

/// The names readers give the docs without a stored name (from M1) under one parent.
#[derive(Debug, Default)]
struct Derived {
    by_id: BTreeMap<BlockId, String>,
    /// Lower-cased derived name → id (derived names are unique ignoring case).
    by_lower: BTreeMap<String, BlockId>,
}

/// `Derived` per parent, computed on first use and dropped when that parent's docs or folders
/// change, so lookups under a parent holding nameless docs don't recompute every call.
#[derive(Debug, Default)]
struct DerivedCache(Mutex<BTreeMap<Option<BlockId>, Arc<Derived>>>);

impl DerivedCache {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<Option<BlockId>, Arc<Derived>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn forget(&mut self, parent: &Option<BlockId>) {
        self.0
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .remove(parent);
    }
}

impl Clone for DerivedCache {
    fn clone(&self) -> Self {
        DerivedCache(Mutex::new(self.lock().clone()))
    }
}

/// The name a doc or folder has in the store: its `name` field, or for a removed version's stub
/// (D-3M81W) its id, a neutral segment that keeps what lies below it reachable. `None` for a doc
/// from M1 without a stored name.
fn stored_name(b: &Block) -> Option<&str> {
    if b.is_redacted() {
        return Some(b.id.as_str());
    }
    b.field_str("name")
}

/// One state's blocks and the maps derived from them, held in persistent maps so that a clone is
/// cheap and `with` copies only the paths to the entries it changes. It holds the project's own
/// blocks only: blocks a repo link delivered live in the read state's foreign state
/// (`crate::foreign`), beside this tree, and never enter its maps, its names or any index built
/// from it.
#[derive(Clone, Debug, Default)]
pub struct Materialized {
    blocks: OrdMap<BlockId, Arc<Block>>,
    versions: OrdMap<BlockId, Hash>,
    children: OrdMap<Option<BlockId>, OrdSet<(String, BlockId)>>,
    /// Docs and folders with a stored name (a removed one's: its id), by (parent, lower-cased
    /// name).
    names: OrdMap<(Option<BlockId>, String), OrdSet<BlockId>>,
    /// How many docs without a stored name (from M1) each parent holds.
    nameless: OrdMap<Option<BlockId>, usize>,
    derived: DerivedCache,
}

/// Why a path did not resolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathMiss {
    /// The path of the deepest folder reached; None means the top level.
    pub reached: Option<String>,
    /// The names under it.
    pub children: Vec<String>,
    /// The names that matched the failing segment ignoring case, when more than one did.
    pub ambiguous: Vec<String>,
}

impl Materialized {
    pub fn build(snapshot: StateSnapshot, blocks: BTreeMap<BlockId, Block>) -> Materialized {
        let mut m = Materialized {
            versions: snapshot.blocks.into_iter().collect(),
            ..Materialized::default()
        };
        for (_, b) in blocks {
            m.insert(Arc::new(b));
        }
        m
    }

    /// This state moved to the store state `target`: the result shares every block whose version
    /// is the same in both, and reads each other block of `target` with `read`. It equals
    /// `Materialized::build` of `target`, but holds only the blocks that differ from `self`, so a
    /// scope near canon (an old landing, a proposal version, a view) does not decode a private
    /// copy of the whole project. `self` is unchanged.
    pub fn moved_to<E>(
        &self,
        target: &StateSnapshot,
        mut read: impl FnMut(&Hash) -> Result<Block, E>,
    ) -> Result<Materialized, E> {
        let mut next = self.clone();
        let gone: Vec<BlockId> = self
            .versions
            .iter()
            .filter(|(id, v)| target.blocks.get(*id) != Some(*v))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &gone {
            next.remove(id);
        }
        for (id, v) in &target.blocks {
            if self.versions.get(id) != Some(v) {
                next.insert(Arc::new(read(v)?));
            }
        }
        Ok(next)
    }

    /// The blocks that differ between this state and `other`: this state's blocks that are
    /// changed or absent there, then `other`'s blocks that are changed or absent here. A
    /// structure built from single blocks (the graph, the lexicon) carries from this state to
    /// `other` by removing the first and adding the second.
    pub fn delta_to<'a>(&'a self, other: &'a Materialized) -> (Vec<&'a Block>, Vec<&'a Block>) {
        let old = self
            .blocks
            .iter()
            .filter(|(id, _)| other.versions.get(*id) != self.versions.get(*id))
            .map(|(_, b)| &**b)
            .collect();
        let new = other
            .blocks
            .iter()
            .filter(|(id, _)| self.versions.get(*id) != other.versions.get(*id))
            .map(|(_, b)| &**b)
            .collect();
        (old, new)
    }

    /// Whether `other` holds the same blocks at the same versions, with the same tree and names
    /// under each parent (an emptied set counts as none). Tests compare a scope moved from canon
    /// with a full build of it.
    #[doc(hidden)]
    pub fn same_as(&self, other: &Materialized) -> bool {
        fn sets<K: Clone + Ord, V: Clone + Ord>(m: &OrdMap<K, OrdSet<V>>) -> Vec<(K, OrdSet<V>)> {
            m.iter()
                .filter(|(_, s)| !s.is_empty())
                .map(|(k, s)| (k.clone(), s.clone()))
                .collect()
        }
        let nameless = |m: &Materialized| {
            m.nameless
                .iter()
                .filter(|(_, n)| **n > 0)
                .map(|(p, n)| (p.clone(), *n))
                .collect::<Vec<_>>()
        };
        self.versions == other.versions
            && self.blocks.len() == other.blocks.len()
            && self
                .blocks
                .iter()
                .all(|(id, b)| other.blocks.get(id).is_some_and(|o| **o == **b))
            && sets(&self.children) == sets(&other.children)
            && sets(&self.names) == sets(&other.names)
            && nameless(self) == nameless(other)
    }

    /// This state with `ops` applied in order. `self` is unchanged; the result shares every
    /// block the ops do not name. O(ops × log n).
    pub fn with(&self, ops: &[Op]) -> Materialized {
        let mut next = self.clone();
        for op in ops {
            match op {
                Op::Create { block } | Op::Update { block, .. } => {
                    next.remove(&block.id);
                    next.insert(Arc::new(block.clone()));
                }
                Op::Delete { id, .. } => next.remove(id),
            }
        }
        next
    }

    fn insert(&mut self, b: Arc<Block>) {
        self.children
            .entry(b.parent.clone())
            .or_default()
            .insert((b.order.clone(), b.id.clone()));
        if tree::is_tree_type(&b.block_type) {
            self.derived.forget(&b.parent);
            match stored_name(&b) {
                Some(n) => {
                    self.names
                        .entry((b.parent.clone(), n.to_ascii_lowercase()))
                        .or_default()
                        .insert(b.id.clone());
                }
                None => *self.nameless.entry(b.parent.clone()).or_default() += 1,
            }
        }
        self.versions.insert(b.id.clone(), b.version_hash());
        self.blocks.insert(b.id.clone(), b);
    }

    fn remove(&mut self, id: &BlockId) {
        if let Some(old) = self.blocks.remove(id) {
            if let Some(set) = self.children.get_mut(&old.parent) {
                set.remove(&(old.order.clone(), old.id.clone()));
            }
            if tree::is_tree_type(&old.block_type) {
                self.derived.forget(&old.parent);
                match stored_name(&old) {
                    Some(n) => {
                        let key = (old.parent.clone(), n.to_ascii_lowercase());
                        if let Some(set) = self.names.get_mut(&key) {
                            set.remove(&old.id);
                            if set.is_empty() {
                                self.names.remove(&key);
                            }
                        }
                    }
                    None => {
                        if let Some(c) = self.nameless.get_mut(&old.parent) {
                            *c = c.saturating_sub(1);
                        }
                    }
                }
            }
        }
        self.versions.remove(id);
    }

    pub fn get(&self, id: &BlockId) -> Option<&Block> {
        self.blocks.get(id).map(|b| &**b)
    }

    /// Test hook: the shared pointer holding `id`'s block, to observe structural sharing.
    #[doc(hidden)]
    pub fn block_arc(&self, id: &BlockId) -> Option<Arc<Block>> {
        self.blocks.get(id).cloned()
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Every block, in `BlockId` order.
    pub fn iter(&self) -> impl Iterator<Item = &Block> + '_ {
        self.blocks.values().map(|b| &**b)
    }

    /// Every block id, in order.
    pub fn ids(&self) -> impl Iterator<Item = &BlockId> + '_ {
        self.blocks.keys()
    }

    /// The version hash of a block in this state.
    pub fn version_of(&self, id: &BlockId) -> Option<Hash> {
        self.versions.get(id).copied()
    }

    /// Every (id, version), in id order.
    pub fn versions(&self) -> impl Iterator<Item = (&BlockId, &Hash)> + '_ {
        self.versions.iter()
    }

    /// A fresh snapshot holding every (id, version). O(n).
    pub fn snapshot(&self) -> StateSnapshot {
        StateSnapshot {
            blocks: self.versions.iter().map(|(k, v)| (k.clone(), *v)).collect(),
        }
    }

    pub fn snapshot_id(&self) -> Hash {
        self.snapshot().id()
    }

    pub fn children(&self, parent: Option<&BlockId>) -> Vec<&Block> {
        self.children
            .get(&parent.cloned())
            .map(|set| set.iter().filter_map(|(_, id)| self.get(id)).collect())
            .unwrap_or_default()
    }

    pub fn doc_of(&self, id: &BlockId) -> Option<&Block> {
        let mut cur = self.get(id)?;
        for _ in 0..=self.blocks.len() {
            if cur.block_type == "doc" {
                return Some(cur);
            }
            cur = self.get(cur.parent.as_ref()?)?;
        }
        None
    }

    /// The derived names of the docs without a stored name under `parent`.
    fn derived(&self, parent: Option<&BlockId>) -> Arc<Derived> {
        let key = parent.cloned();
        if self.nameless.get(&key).copied().unwrap_or(0) == 0 {
            return Arc::default();
        }
        if let Some(d) = self.derived.lock().get(&key) {
            return d.clone();
        }
        let kids: Vec<&Block> = self
            .children(parent)
            .into_iter()
            .filter(|b| tree::is_tree_type(&b.block_type))
            .collect();
        let mut taken: BTreeSet<String> = kids
            .iter()
            .filter_map(|b| stored_name(b))
            .map(|n| n.to_ascii_lowercase())
            .collect();
        let mut nameless: Vec<&Block> = kids
            .into_iter()
            .filter(|b| stored_name(b).is_none())
            .collect();
        nameless.sort_by(|a, b| a.id.cmp(&b.id));
        let mut d = Derived::default();
        for b in nameless {
            let n = tree::dedupe(&tree::default_name(b.field_str("title"), &b.id), &taken);
            let lower = n.to_ascii_lowercase();
            taken.insert(lower.clone());
            d.by_lower.insert(lower, b.id.clone());
            d.by_id.insert(b.id.clone(), n);
        }
        let d = Arc::new(d);
        self.derived.lock().insert(key, d.clone());
        d
    }

    /// Whether a doc or a folder directly under `parent` has no stored name: its effective name
    /// is derived against its siblings' names.
    pub(crate) fn has_nameless_under(&self, parent: Option<&BlockId>) -> bool {
        self.nameless.get(&parent.cloned()).copied().unwrap_or(0) > 0
    }

    /// The name of every doc and folder directly under `parent`: its stored name or, for a doc
    /// from M1 without one, its effective name (default name, de-duplicated in id order).
    pub fn names_under(&self, parent: Option<&BlockId>) -> BTreeMap<BlockId, String> {
        let derived = self.derived(parent);
        self.children(parent)
            .into_iter()
            .filter(|b| tree::is_tree_type(&b.block_type))
            .filter_map(|b| {
                let n = match stored_name(b) {
                    Some(n) => n.to_string(),
                    None => derived.by_id.get(&b.id)?.clone(),
                };
                Some((b.id.clone(), n))
            })
            .collect()
    }

    pub fn name_of(&self, id: &BlockId) -> Option<String> {
        let b = self.get(id)?;
        if !tree::is_tree_type(&b.block_type) {
            return None;
        }
        match stored_name(b) {
            Some(n) => Some(n.to_string()),
            None => self.derived(b.parent.as_ref()).by_id.get(id).cloned(),
        }
    }

    /// The docs and folders under `parent` whose name, ignoring case, is `lower` (lower-cased).
    pub fn named(&self, parent: Option<&BlockId>, lower: &str) -> Vec<BlockId> {
        let mut out: Vec<BlockId> = self
            .names
            .get(&(parent.cloned(), lower.to_string()))
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        if let Some(id) = self.derived(parent).by_lower.get(lower) {
            out.push(id.clone());
        }
        out
    }

    /// The label readers show for a block: its `title`, or `Content removed.` for a removed
    /// version's stub (D-3M81W), never a title of the removed version.
    pub fn label_of(&self, id: &BlockId) -> Option<&str> {
        let b = self.get(id)?;
        if b.is_redacted() {
            return Some(CONTENT_REMOVED);
        }
        b.field_str("title")
    }

    pub fn path_of(&self, id: &BlockId) -> Option<String> {
        let mut cur = self.get(id)?;
        for _ in 0..=self.blocks.len() {
            if tree::is_tree_type(&cur.block_type) {
                break;
            }
            cur = self.get(cur.parent.as_ref()?)?;
        }
        let mut parts = vec![];
        let mut node = Some(cur);
        for _ in 0..=self.blocks.len() {
            let Some(b) = node else { break };
            parts.push(self.name_of(&b.id)?);
            node = b.parent.as_ref().and_then(|p| self.get(p));
        }
        parts.reverse();
        Some(parts.join("/"))
    }

    /// How many folders are on `id`'s chain, itself included; stops counting past
    /// `tree::MAX_FOLDER_DEPTH + 1` (and on a parent loop in a damaged store).
    pub fn folder_depth(&self, id: &BlockId) -> usize {
        let mut n = 0;
        let mut cur = self.get(id);
        for _ in 0..=self.blocks.len() {
            let Some(b) = cur else { break };
            if b.block_type == tree::FOLDER {
                n += 1;
                if n > tree::MAX_FOLDER_DEPTH {
                    break;
                }
            }
            cur = b.parent.as_ref().and_then(|p| self.get(p));
        }
        n
    }

    /// How many levels of folders lie below `id` (0: none); stops past `tree::MAX_FOLDER_DEPTH`.
    pub fn folder_height(&self, id: &BlockId) -> usize {
        let mut deepest = 0;
        let mut stack = vec![(id.clone(), 0usize)];
        while let Some((cur, level)) = stack.pop() {
            deepest = deepest.max(level);
            if level > tree::MAX_FOLDER_DEPTH {
                continue;
            }
            for c in self.children(Some(&cur)) {
                if c.block_type == tree::FOLDER {
                    stack.push((c.id.clone(), level + 1));
                }
            }
        }
        deepest
    }

    pub fn child_named(
        &self,
        parent: Option<&BlockId>,
        name: &str,
    ) -> Result<BlockId, Vec<String>> {
        let hits: Vec<(BlockId, String)> = self
            .named(parent, &name.to_ascii_lowercase())
            .into_iter()
            .filter_map(|id| Some((id.clone(), self.name_of(&id)?)))
            .collect();
        if let Some((id, _)) = hits.iter().find(|(_, n)| n == name) {
            return Ok(id.clone());
        }
        match hits.as_slice() {
            [(id, _)] => Ok(id.clone()),
            many => Err(many.iter().map(|(_, n)| n.clone()).collect()),
        }
    }

    pub fn resolve_path(&self, path: &str) -> Result<BlockId, PathMiss> {
        let mut cur: Option<BlockId> = None;
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            match self.child_named(cur.as_ref(), seg) {
                Ok(id) => cur = Some(id),
                Err(ambiguous) => {
                    return Err(PathMiss {
                        reached: cur.as_ref().and_then(|c| self.path_of(c)),
                        children: self.names_under(cur.as_ref()).into_values().collect(),
                        ambiguous,
                    });
                }
            }
        }
        cur.ok_or_else(|| PathMiss {
            reached: None,
            children: self.names_under(None).into_values().collect(),
            ambiguous: vec![],
        })
    }
}

#[cfg(feature = "qa-memory-census")]
impl Materialized {
    /// QA only: the blocks and their versions.
    pub(crate) fn census_content(&self, v: &mut dyn rdy_graph::census::Visit) {
        use rdy_graph::census::*;
        ord_map(v, &self.blocks);
        for (id, b) in &self.blocks {
            text(v, id.as_str());
            if arc(v, b) {
                block(v, b);
            }
        }
        ord_map(v, &self.versions);
        for id in self.versions.keys() {
            text(v, id.as_str());
        }
    }

    /// QA only: the maps derived from the blocks.
    pub(crate) fn census_index(&self, v: &mut dyn rdy_graph::census::Visit) {
        use rdy_graph::census::*;
        let id = |v: &mut dyn Visit, id: &Option<BlockId>| {
            if let Some(id) = id {
                text(v, id.as_str());
            }
        };
        ord_map(v, &self.children);
        for (parent, set) in &self.children {
            id(v, parent);
            ord_set(v, set);
            for (order, child) in set {
                string(v, order);
                text(v, child.as_str());
            }
        }
        ord_map(v, &self.names);
        for ((parent, name), set) in &self.names {
            id(v, parent);
            string(v, name);
            ord_set(v, set);
            for child in set {
                text(v, child.as_str());
            }
        }
        ord_map(v, &self.nameless);
        for parent in self.nameless.keys() {
            id(v, parent);
        }
        let derived = self.derived.lock();
        btree_map(v, &derived);
        for (parent, d) in derived.iter() {
            id(v, parent);
            if arc(v, d) {
                btree_map(v, &d.by_id);
                for (child, name) in &d.by_id {
                    text(v, child.as_str());
                    string(v, name);
                }
                btree_map(v, &d.by_lower);
                for (name, child) in &d.by_lower {
                    string(v, name);
                    text(v, child.as_str());
                }
            }
        }
    }

    /// QA only: every allocation of the materialization.
    pub fn census(&self, v: &mut dyn rdy_graph::census::Visit) {
        self.census_content(v);
        self.census_index(v);
    }
}
