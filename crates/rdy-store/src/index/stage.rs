//! The index's one apply computation, run without a write (D-ZNZZK "One computation, two
//! uses"). [`Index::apply`] and [`Index::stage`] run the same derivation of every row change
//! (`super::derive_rows`) over a [`TableRows`]: the write transaction, whose rows it writes, or
//! a read transaction under an in-memory [`IndexDelta`], which collects the rows instead. So a
//! staged move and the move's write cannot drift.
use super::{
    ASSESSMENT_PROPOSALS, CARRIERS, DELETERS, DISPUTE_LANDINGS, DISPUTE_RESOLUTIONS, HOLDER_COUNTS,
    Index, IndexEntry, LANDED, LANDING_CARRIES, LANDING_DEPTHS, LANDING_WAITS, META, OBJECTS,
    OPEN_PROPOSALS, OPEN_SUSPECTS, OPEN_TENSIONS, PLAN_DECISIONS, PLAN_DEFERRALS, PLAN_PROPOSALS,
    PLAN_SEALS, PRODUCERS, REDACTION_ACTIVE, REDACTION_APPLIED, REDACTION_CARRIED_AT,
    REDACTION_CARRIERS, REDACTION_ITEMS, REDACTION_OBJECTS, REDACTION_SPANS, REFS, REPLAYS,
    SIGNATURES, SNAPSHOT_DELTAS, TYPED, VIEW_OPS,
};
use crate::error::{StoreError, db};
use redb::{ReadableTableMetadata, TableDefinition};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

/// A table the apply computation reads or writes: every table of the index but `diagrams`,
/// which holds drawings, not log rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Tbl {
    Objects,
    Typed,
    Producers,
    ViewOps,
    Landed,
    LandingCarries,
    Replays,
    Carriers,
    Deleters,
    Refs,
    OpenTensions,
    OpenSuspects,
    OpenProposals,
    Meta,
    RedactionCarriers,
    RedactionItems,
    RedactionObjects,
    RedactionApplied,
    RedactionActive,
    RedactionSpans,
    RedactionCarriedAt,
    Signatures,
    PlanSeals,
    PlanDecisions,
    PlanDeferrals,
    PlanProposals,
    AssessmentProposals,
    DisputeLandings,
    DisputeResolutions,
    HolderCounts,
    LandingDepths,
    LandingWaits,
    SnapshotDeltas,
}

/// A table's definition: its keys are bytes, or text (`refs`, `open_proposals`, `meta`).
pub(crate) enum Def {
    Bytes(TableDefinition<'static, &'static [u8], &'static [u8]>),
    Text(TableDefinition<'static, &'static str, &'static [u8]>),
}

impl Tbl {
    /// Every table, in the order of [`Tbl`].
    pub(crate) const ALL: [Tbl; 33] = [
        Tbl::Objects,
        Tbl::Typed,
        Tbl::Producers,
        Tbl::ViewOps,
        Tbl::Landed,
        Tbl::LandingCarries,
        Tbl::Replays,
        Tbl::Carriers,
        Tbl::Deleters,
        Tbl::Refs,
        Tbl::OpenTensions,
        Tbl::OpenSuspects,
        Tbl::OpenProposals,
        Tbl::Meta,
        Tbl::RedactionCarriers,
        Tbl::RedactionItems,
        Tbl::RedactionObjects,
        Tbl::RedactionApplied,
        Tbl::RedactionActive,
        Tbl::RedactionSpans,
        Tbl::RedactionCarriedAt,
        Tbl::Signatures,
        Tbl::PlanSeals,
        Tbl::PlanDecisions,
        Tbl::PlanDeferrals,
        Tbl::PlanProposals,
        Tbl::AssessmentProposals,
        Tbl::DisputeLandings,
        Tbl::DisputeResolutions,
        Tbl::HolderCounts,
        Tbl::LandingDepths,
        Tbl::LandingWaits,
        Tbl::SnapshotDeltas,
    ];

    pub(crate) fn def(self) -> Def {
        match self {
            Tbl::Objects => Def::Bytes(OBJECTS),
            Tbl::Typed => Def::Bytes(TYPED),
            Tbl::Producers => Def::Bytes(PRODUCERS),
            Tbl::ViewOps => Def::Bytes(VIEW_OPS),
            Tbl::Landed => Def::Bytes(LANDED),
            Tbl::LandingCarries => Def::Bytes(LANDING_CARRIES),
            Tbl::Replays => Def::Bytes(REPLAYS),
            Tbl::Carriers => Def::Bytes(CARRIERS),
            Tbl::Deleters => Def::Bytes(DELETERS),
            Tbl::Refs => Def::Text(REFS),
            Tbl::OpenTensions => Def::Bytes(OPEN_TENSIONS),
            Tbl::OpenSuspects => Def::Bytes(OPEN_SUSPECTS),
            Tbl::OpenProposals => Def::Text(OPEN_PROPOSALS),
            Tbl::Meta => Def::Text(META),
            Tbl::RedactionCarriers => Def::Bytes(REDACTION_CARRIERS),
            Tbl::RedactionItems => Def::Bytes(REDACTION_ITEMS),
            Tbl::RedactionObjects => Def::Bytes(REDACTION_OBJECTS),
            Tbl::RedactionApplied => Def::Bytes(REDACTION_APPLIED),
            Tbl::RedactionActive => Def::Bytes(REDACTION_ACTIVE),
            Tbl::RedactionSpans => Def::Bytes(REDACTION_SPANS),
            Tbl::RedactionCarriedAt => Def::Bytes(REDACTION_CARRIED_AT),
            Tbl::Signatures => Def::Bytes(SIGNATURES),
            Tbl::PlanSeals => Def::Bytes(PLAN_SEALS),
            Tbl::PlanDecisions => Def::Bytes(PLAN_DECISIONS),
            Tbl::PlanDeferrals => Def::Bytes(PLAN_DEFERRALS),
            Tbl::PlanProposals => Def::Bytes(PLAN_PROPOSALS),
            Tbl::AssessmentProposals => Def::Bytes(ASSESSMENT_PROPOSALS),
            Tbl::DisputeLandings => Def::Bytes(DISPUTE_LANDINGS),
            Tbl::DisputeResolutions => Def::Bytes(DISPUTE_RESOLUTIONS),
            Tbl::HolderCounts => Def::Bytes(HOLDER_COUNTS),
            Tbl::LandingDepths => Def::Bytes(LANDING_DEPTHS),
            Tbl::LandingWaits => Def::Bytes(LANDING_WAITS),
            Tbl::SnapshotDeltas => Def::Bytes(SNAPSHOT_DELTAS),
        }
    }

    /// The table's name in the index file.
    pub fn name(self) -> &'static str {
        match self {
            Tbl::Objects => "objects",
            Tbl::Typed => "typed",
            Tbl::Producers => "producers",
            Tbl::ViewOps => "view_ops",
            Tbl::Landed => "landed",
            Tbl::LandingCarries => "landing_carries",
            Tbl::Replays => "replays",
            Tbl::Carriers => "carriers",
            Tbl::Deleters => "deleters",
            Tbl::Refs => "refs",
            Tbl::OpenTensions => "open_tensions",
            Tbl::OpenSuspects => "open_suspects",
            Tbl::OpenProposals => "open_proposals",
            Tbl::Meta => "meta",
            Tbl::RedactionCarriers => "redaction_carriers",
            Tbl::RedactionItems => "redaction_items",
            Tbl::RedactionObjects => "redaction_objects",
            Tbl::RedactionApplied => "redaction_applied",
            Tbl::RedactionActive => "redaction_active",
            Tbl::RedactionSpans => "redaction_spans",
            Tbl::RedactionCarriedAt => "redaction_carried_at",
            Tbl::Signatures => "signatures",
            Tbl::PlanSeals => "plan_seals",
            Tbl::PlanDecisions => "plan_decisions",
            Tbl::PlanDeferrals => "plan_deferrals",
            Tbl::PlanProposals => "plan_proposals",
            Tbl::AssessmentProposals => "assessment_proposals",
            Tbl::DisputeLandings => "dispute_landings",
            Tbl::DisputeResolutions => "dispute_resolutions",
            Tbl::HolderCounts => "holder_counts",
            Tbl::LandingDepths => "landing_depths",
            Tbl::LandingWaits => "landing_waits",
            Tbl::SnapshotDeltas => "snapshot_deltas",
        }
    }

    /// The table named `name`, if the apply computation keeps it.
    pub(crate) fn named(name: &str) -> Option<Tbl> {
        Tbl::ALL.into_iter().find(|t| t.name() == name)
    }
}

/// Rows of one table in key order: each key with its value.
pub(crate) type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// An [`IndexDelta`]'s changes of one table in a key range, in key order: each key with the
/// value set, or none for a removal.
pub(crate) type DeltaRange<'a> = Vec<(&'a [u8], Option<&'a [u8]>)>;

/// An [`IndexDelta`]'s changes of one table by key: the value set, or none for a removal.
pub(crate) type DeltaRows = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// A text table's key as text: every text key the apply writes comes from a `String`.
pub(crate) fn text_key(key: &[u8]) -> Result<&str, StoreError> {
    std::str::from_utf8(key)
        .map_err(|_| StoreError::Decode("an index text key is not UTF-8".into()))
}

/// What the apply computation reads: one row by key, the rows of a key range, and a table's
/// row count.
pub(crate) trait TableSource {
    /// The value of `key` in `t`.
    fn get(&mut self, t: Tbl, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;
    /// The rows of `t` with keys in `lo..hi`, in key order.
    fn range(&mut self, t: Tbl, lo: &[u8], hi: &[u8]) -> Result<Rows, StoreError>;
    /// How many rows `t` holds.
    fn len(&mut self, t: Tbl) -> Result<u64, StoreError>;
}

/// What the apply computation changes: a row set or removed, or a table emptied. Each change
/// is read back by the [`TableSource`] reads that follow it.
pub(crate) trait TableRows: TableSource {
    /// Sets `key` to `value` in `t`; returns whether `key` held a row before.
    fn set(&mut self, t: Tbl, key: &[u8], value: &[u8]) -> Result<bool, StoreError>;
    /// Removes `key` from `t`, if it holds a row.
    fn remove(&mut self, t: Tbl, key: &[u8]) -> Result<(), StoreError>;
    /// Removes every row of `t`.
    fn clear(&mut self, t: Tbl) -> Result<(), StoreError>;
}

/// The changes of one table in an [`IndexDelta`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TableDelta {
    /// Every row of the table before the delta is gone.
    cleared: bool,
    /// By key: the value set (`Some`) or a removal (`None`).
    rows: DeltaRows,
}

/// The index rows a batch of entries changes, computed over a read transaction without a write
/// ([`Index::stage`]): for each table it touches, the rows to set and the keys to remove, in key
/// order, and whether the table is emptied first (a force rebuilds `landed`). It names no table
/// the entries do not change, and holds no row whose value stays as it was. `meta`'s position
/// keys (`indexed_upto` and the two kept beside it) are left out: the write that applies the
/// entries sets them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexDelta {
    tables: BTreeMap<Tbl, TableDelta>,
}

impl IndexDelta {
    /// The names of the tables the delta changes, in [`Tbl`] order.
    pub fn tables(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.tables.keys().map(|t| t.name())
    }

    /// Whether table `table` is emptied before the delta's rows: they are then all its rows.
    pub fn cleared(&self, table: &str) -> bool {
        self.of(table).is_some_and(|d| d.cleared)
    }

    /// The rows the delta sets in table `table`, in key order.
    pub fn sets(&self, table: &str) -> impl Iterator<Item = (&[u8], &[u8])> + '_ {
        self.of(table)
            .into_iter()
            .flat_map(|d| d.rows.iter())
            .filter_map(|(k, v)| v.as_deref().map(|v| (&k[..], v)))
    }

    /// The keys the delta removes from table `table`, in key order.
    pub fn removes(&self, table: &str) -> impl Iterator<Item = &[u8]> + '_ {
        self.of(table)
            .into_iter()
            .flat_map(|d| d.rows.iter())
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| &k[..])
    }

    /// How many rows the delta sets and removes, over every table.
    pub fn row_count(&self) -> usize {
        self.tables.values().map(|d| d.rows.len()).sum()
    }

    fn of(&self, table: &str) -> Option<&TableDelta> {
        Tbl::named(table).and_then(|t| self.tables.get(&t))
    }

    /// The value of `key` in `t` as the delta has it: `Some(Some(v))` set, `Some(None)` absent
    /// (removed, or not set in a cleared table), `None` when the delta does not know it.
    pub(crate) fn lookup(&self, t: Tbl, key: &[u8]) -> Option<Option<&[u8]>> {
        let d = self.tables.get(&t)?;
        match d.rows.get(key) {
            Some(v) => Some(v.as_deref()),
            None if d.cleared => Some(None),
            None => None,
        }
    }

    /// The delta's rows of `t` in `lo..hi` (a removal as `None`), and whether `t` is cleared.
    pub(crate) fn rows_in(&self, t: Tbl, lo: &[u8], hi: &[u8]) -> (bool, DeltaRange<'_>) {
        match self.tables.get(&t) {
            None => (false, vec![]),
            Some(d) => (
                d.cleared,
                d.rows
                    .range::<[u8], _>((
                        std::ops::Bound::Included(lo),
                        std::ops::Bound::Excluded(hi),
                    ))
                    .map(|(k, v)| (&k[..], v.as_deref()))
                    .collect(),
            ),
        }
    }

    /// Every set row and removal of `t`, and whether `t` is cleared (for the merge of a view).
    pub(crate) fn table(&self, t: Tbl) -> Option<(bool, &DeltaRows)> {
        self.tables.get(&t).map(|d| (d.cleared, &d.rows))
    }

    fn entry(&mut self, t: Tbl) -> &mut TableDelta {
        self.tables.entry(t).or_default()
    }
}

/// The index of a read transaction: each table opened once, on first use.
struct Base<'r> {
    r: &'r redb::ReadTransaction,
    bytes: BTreeMap<Tbl, redb::ReadOnlyTable<&'static [u8], &'static [u8]>>,
    texts: BTreeMap<Tbl, redb::ReadOnlyTable<&'static str, &'static [u8]>>,
}

impl Base<'_> {
    fn get(&mut self, t: Tbl, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(match t.def() {
            Def::Bytes(def) => {
                let table = match self.bytes.entry(t) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(self.r.open_table(def).map_err(db)?),
                };
                table.get(key).map_err(db)?.map(|v| v.value().to_vec())
            }
            Def::Text(def) => {
                let table = match self.texts.entry(t) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(self.r.open_table(def).map_err(db)?),
                };
                table
                    .get(text_key(key)?)
                    .map_err(db)?
                    .map(|v| v.value().to_vec())
            }
        })
    }

    fn range(&mut self, t: Tbl, lo: &[u8], hi: &[u8]) -> Result<Rows, StoreError> {
        let mut out = vec![];
        match t.def() {
            Def::Bytes(def) => {
                let table = match self.bytes.entry(t) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(self.r.open_table(def).map_err(db)?),
                };
                for item in table.range(lo..hi).map_err(db)? {
                    let (k, v) = item.map_err(db)?;
                    out.push((k.value().to_vec(), v.value().to_vec()));
                }
            }
            Def::Text(def) => {
                let table = match self.texts.entry(t) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(self.r.open_table(def).map_err(db)?),
                };
                for item in table.range(text_key(lo)?..text_key(hi)?).map_err(db)? {
                    let (k, v) = item.map_err(db)?;
                    out.push((k.value().as_bytes().to_vec(), v.value().to_vec()));
                }
            }
        }
        Ok(out)
    }

    fn len(&mut self, t: Tbl) -> Result<u64, StoreError> {
        match t.def() {
            Def::Bytes(def) => {
                let table = match self.bytes.entry(t) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(self.r.open_table(def).map_err(db)?),
                };
                table.len().map_err(db)
            }
            Def::Text(def) => {
                let table = match self.texts.entry(t) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(self.r.open_table(def).map_err(db)?),
                };
                table.len().map_err(db)
            }
        }
    }
}

/// The apply computation's rows over a read transaction: each change goes into an
/// [`IndexDelta`], and each read sees the delta over the transaction's rows.
struct StageRows<'r> {
    base: Base<'r>,
    delta: IndexDelta,
}

impl TableSource for StageRows<'_> {
    fn get(&mut self, t: Tbl, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        match self.delta.lookup(t, key) {
            Some(v) => Ok(v.map(<[u8]>::to_vec)),
            None => self.base.get(t, key),
        }
    }

    fn range(&mut self, t: Tbl, lo: &[u8], hi: &[u8]) -> Result<Rows, StoreError> {
        let (cleared, mine) = self.delta.rows_in(t, lo, hi);
        let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = if cleared {
            BTreeMap::new()
        } else {
            self.base.range(t, lo, hi)?.into_iter().collect()
        };
        for (k, v) in mine {
            match v {
                Some(v) => merged.insert(k.to_vec(), v.to_vec()),
                None => merged.remove(k),
            };
        }
        Ok(merged.into_iter().collect())
    }

    fn len(&mut self, t: Tbl) -> Result<u64, StoreError> {
        let Some((cleared, rows)) = self.delta.table(t) else {
            return self.base.len(t);
        };
        if cleared {
            return Ok(rows.values().filter(|v| v.is_some()).count() as u64);
        }
        let rows: Vec<(Vec<u8>, bool)> =
            rows.iter().map(|(k, v)| (k.clone(), v.is_some())).collect();
        let mut n = self.base.len(t)?;
        for (k, present) in rows {
            let was = self.base.get(t, &k)?.is_some();
            match (was, present) {
                (false, true) => n += 1,
                (true, false) => n -= 1,
                _ => {}
            }
        }
        Ok(n)
    }
}

impl TableRows for StageRows<'_> {
    fn set(&mut self, t: Tbl, key: &[u8], value: &[u8]) -> Result<bool, StoreError> {
        let had = self.get(t, key)?.is_some();
        self.delta
            .entry(t)
            .rows
            .insert(key.to_vec(), Some(value.to_vec()));
        Ok(had)
    }

    fn remove(&mut self, t: Tbl, key: &[u8]) -> Result<(), StoreError> {
        self.delta.entry(t).rows.insert(key.to_vec(), None);
        Ok(())
    }

    fn clear(&mut self, t: Tbl) -> Result<(), StoreError> {
        let d = self.delta.entry(t);
        d.cleared = true;
        d.rows.clear();
        Ok(())
    }
}

impl StageRows<'_> {
    /// The delta with each change that leaves a row as it was left out: a set to the value the
    /// row holds, and a removal of a key that holds none. A cleared table keeps every row it
    /// sets, which are all its rows, and no removal.
    fn finish(mut self) -> Result<IndexDelta, StoreError> {
        let mut out = IndexDelta::default();
        let tables = std::mem::take(&mut self.delta.tables);
        for (t, d) in tables {
            let mut kept = TableDelta {
                cleared: d.cleared,
                rows: BTreeMap::new(),
            };
            for (k, v) in d.rows {
                if d.cleared {
                    if v.is_some() {
                        kept.rows.insert(k, v);
                    }
                    continue;
                }
                let was = self.base.get(t, &k)?;
                if was != v {
                    kept.rows.insert(k, v);
                }
            }
            if kept.cleared || !kept.rows.is_empty() {
                out.tables.insert(t, kept);
            }
        }
        Ok(out)
    }
}

impl Index {
    /// The rows that applying `entries` changes, computed over `base` without a write
    /// (D-ZNZZK): the apply's own computation (`Index::apply`), run over `base` and an
    /// in-memory delta. The delta leaves out `meta`'s position keys, which the write sets.
    /// `base` is the index the entries would apply to; a redaction apply among them marks no
    /// reader of this index.
    pub fn stage(
        &self,
        base: &redb::ReadTransaction,
        entries: &[IndexEntry],
    ) -> Result<IndexDelta, StoreError> {
        let mut rows = StageRows {
            base: Base {
                r: base,
                bytes: BTreeMap::new(),
                texts: BTreeMap::new(),
            },
            delta: IndexDelta::default(),
        };
        let mut effects = super::Effects::default();
        super::derive_rows(&mut rows, entries, None, &mut effects)?;
        rows.finish()
    }

    /// [`Index::stage`] over the index as it stands, when its `indexed_upto` is `at`; none when
    /// the index moved past `at`.
    pub(crate) fn stage_at(
        &self,
        entries: &[IndexEntry],
        at: crate::segment::Location,
    ) -> Result<Option<IndexDelta>, StoreError> {
        let r = self.begin_read()?;
        let upto = super::acknowledged_in(&r)?.unwrap_or(crate::segment::Location {
            segment: 0,
            offset: 0,
        });
        if upto != at {
            return Ok(None);
        }
        self.stage(&r, entries).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use redb::TableHandle;

    #[test]
    fn each_table_names_its_definition() {
        for t in Tbl::ALL {
            let name = match t.def() {
                Def::Bytes(d) => d.name().to_string(),
                Def::Text(d) => d.name().to_string(),
            };
            assert_eq!(name, t.name());
            assert_eq!(Tbl::named(t.name()), Some(t));
        }
    }
}
