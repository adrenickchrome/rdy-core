//! The index's read seam (D-ZNZZK "The reads"): every query of the index opens its tables
//! through [`ReadTables::table`]. Over a plain read transaction a table is the live redb table,
//! as it always was. Over an [`IndexView`] that carries a move's overlay ([`IndexOverlay`]) a
//! table the overlay changes is a merged view: a key the overlay removes is absent, a key it
//! sets reads its value, a table it clears holds only its rows, and every other key reads the
//! live table. A range merges both sorted sources in key order.
//!
//! The overlay is memory only: nothing here writes.
use super::stage::{DeltaRows, IndexDelta, Tbl};
use crate::segment::Location;
use redb::{
    AccessGuard, Key, ReadOnlyTable, ReadTransaction, ReadableTableMetadata, StorageError,
    TableDefinition, TableError, TableHandle, Value,
};
use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, btree_map};
use std::ops::{Bound, Deref, RangeBounds};
use std::sync::Arc;

/// The index rows a prepared move changes, as a reader of the moved index reads them: the
/// move's [`IndexDelta`], and `meta` with the position keys the move's write sets (the delta
/// leaves them out).
#[derive(Debug)]
pub(crate) struct IndexOverlay {
    /// The live `indexed_upto` the move was prepared at.
    base: Location,
    delta: IndexDelta,
    /// The tables whose rows stand for the delta's: `meta`, with the delta's rows and
    /// `indexed_upto`, `counts_upto` and `landed_upto` at the log end after the move, when it
    /// writes a frame. Each with whether the table is emptied first.
    own: BTreeMap<Tbl, (bool, DeltaRows)>,
}

impl IndexOverlay {
    /// The overlay of `delta`, staged over the index at `base`, whose write ends the log at
    /// `upto` (none when it writes nothing and the position keys stay as they are).
    pub(crate) fn new(delta: IndexDelta, base: Location, upto: Option<Location>) -> IndexOverlay {
        let mut meta = delta
            .table(Tbl::Meta)
            .map(|(_, rows)| rows.clone())
            .unwrap_or_default();
        if let Some(upto) = upto {
            let at = super::enc(&upto);
            for key in [
                "indexed_upto",
                super::COUNTS_UPTO_KEY,
                super::LANDED_UPTO_KEY,
            ] {
                meta.insert(key.as_bytes().to_vec(), Some(at.clone()));
            }
        }
        let mut own = BTreeMap::new();
        if !meta.is_empty() {
            own.insert(Tbl::Meta, (false, meta));
        }
        IndexOverlay { base, delta, own }
    }

    /// The live `indexed_upto` the move was prepared at: the overlay reads only over it.
    pub(crate) fn base(&self) -> Location {
        self.base
    }

    /// The move's index delta.
    pub(crate) fn delta(&self) -> &IndexDelta {
        &self.delta
    }

    /// Whether `t` is emptied first, and its rows by key (a removal as `None`); none when the
    /// overlay leaves `t` as it is.
    fn rows(&self, t: Tbl) -> Option<(bool, &DeltaRows)> {
        match self.own.get(&t) {
            Some((cleared, rows)) => Some((*cleared, rows)),
            None => self.delta.table(t),
        }
    }
}

/// The read transaction of an [`IndexView`]: its own, or the one its thread holds over the
/// index ([`super::Index::hold_read`]).
pub(crate) enum ViewTxn {
    Own(ReadTransaction),
    Held(Arc<ReadTransaction>),
}

impl From<ReadTransaction> for ViewTxn {
    fn from(txn: ReadTransaction) -> ViewTxn {
        ViewTxn::Own(txn)
    }
}

impl Deref for ViewTxn {
    type Target = ReadTransaction;

    fn deref(&self) -> &ReadTransaction {
        match self {
            ViewTxn::Own(txn) => txn,
            ViewTxn::Held(txn) => txn,
        }
    }
}

/// A read transaction of the index, and the overlay its tables merge, if any.
pub(crate) struct IndexView {
    txn: ViewTxn,
    overlay: Option<Arc<IndexOverlay>>,
}

impl IndexView {
    pub(crate) fn new(txn: impl Into<ViewTxn>, overlay: Option<Arc<IndexOverlay>>) -> IndexView {
        IndexView {
            txn: txn.into(),
            overlay,
        }
    }
}

/// What opens an index table for a read: a plain read transaction (the live table) or an
/// [`IndexView`] (the live table under the view's overlay).
pub(crate) trait ReadTables {
    fn table<K: Key + 'static, V: Value + 'static>(
        &self,
        def: TableDefinition<'_, K, V>,
    ) -> Result<ViewTable<K, V>, TableError>;
}

impl ReadTables for ReadTransaction {
    fn table<K: Key + 'static, V: Value + 'static>(
        &self,
        def: TableDefinition<'_, K, V>,
    ) -> Result<ViewTable<K, V>, TableError> {
        Ok(ViewTable {
            live: self.open_table(def)?,
            over: None,
        })
    }
}

impl ReadTables for IndexView {
    fn table<K: Key + 'static, V: Value + 'static>(
        &self,
        def: TableDefinition<'_, K, V>,
    ) -> Result<ViewTable<K, V>, TableError> {
        // only a table the overlay changes is merged; every other one reads live
        let over = self.overlay.as_ref().and_then(|o| {
            let t = Tbl::named(def.name())?;
            o.rows(t).map(|_| (Arc::clone(o), t))
        });
        Ok(ViewTable {
            live: self.txn.open_table(def)?,
            over,
        })
    }
}

/// One index table as a read sees it: the live table, and the overlay's changes of it, if any.
/// Its reads answer as redb's do: [`ViewTable::get`], [`ViewTable::range`], [`ViewTable::iter`]
/// and [`ViewTable::len`], their errors redb's.
///
/// The overlay's rows are kept in byte order. That is redb's order for the index's keys, which
/// are bytes or text.
pub(crate) struct ViewTable<K: Key + 'static, V: Value + 'static> {
    live: ReadOnlyTable<K, V>,
    over: Option<(Arc<IndexOverlay>, Tbl)>,
}

/// A key or a value a [`ViewTable`] read gives: the live table's, or the overlay's bytes.
pub(crate) enum Guard<'a, T: Value + 'static> {
    Live(AccessGuard<'static, T>),
    Mem(&'a [u8]),
}

impl<T: Value + 'static> Guard<'_, T> {
    /// The key or value, as redb's `AccessGuard::value` gives it.
    pub(crate) fn value(&self) -> T::SelfType<'_> {
        match self {
            Guard::Live(g) => g.value(),
            Guard::Mem(b) => T::from_bytes(b),
        }
    }
}

/// One row of a [`ViewTable`] range: its key and its value.
pub(crate) type ViewItem<'a, K, V> = (Guard<'a, K>, Guard<'a, V>);

impl<K: Key + 'static, V: Value + 'static> ViewTable<K, V> {
    /// Whether the overlay empties this table first, and its rows; none without an overlay.
    fn changes(&self) -> Option<(bool, &DeltaRows)> {
        let (o, t) = self.over.as_ref()?;
        o.rows(*t)
    }

    /// The value of `key`.
    pub(crate) fn get<'k>(
        &self,
        key: impl Borrow<K::SelfType<'k>>,
    ) -> Result<Option<Guard<'_, V>>, StorageError> {
        if let Some((cleared, rows)) = self.changes() {
            let found = rows.get(K::as_bytes(key.borrow()).as_ref());
            match found {
                Some(Some(v)) => return Ok(Some(Guard::Mem(v))),
                Some(None) => return Ok(None),
                None if cleared => return Ok(None),
                None => {}
            }
        }
        Ok(self.live.get(key)?.map(Guard::Live))
    }

    /// The rows with keys in `range`, in key order (both ways).
    pub(crate) fn range<'k, KR>(
        &self,
        range: impl RangeBounds<KR>,
    ) -> Result<ViewRange<'_, K, V>, StorageError>
    where
        KR: Borrow<K::SelfType<'k>>,
    {
        let Some((cleared, rows)) = self.changes() else {
            return Ok(ViewRange::live(self.live.range(range)?));
        };
        let lo = bound_bytes::<K, KR>(range.start_bound());
        let hi = bound_bytes::<K, KR>(range.end_bound());
        let mem = if empty_bounds(&lo, &hi) {
            None
        } else {
            Some(rows.range::<[u8], _>((lo.as_ref().map(|b| &b[..]), hi.as_ref().map(|b| &b[..]))))
        };
        let live = if cleared {
            None
        } else {
            Some(self.live.range(range)?)
        };
        Ok(ViewRange {
            live,
            mem: Some(mem),
            live_front: None,
            live_back: None,
            mem_front: None,
            mem_back: None,
        })
    }

    /// Every row, in key order (both ways).
    pub(crate) fn iter(&self) -> Result<ViewRange<'_, K, V>, StorageError> {
        self.range::<K::SelfType<'_>>(..)
    }

    /// How many rows the table holds.
    pub(crate) fn len(&self) -> Result<u64, StorageError> {
        let Some((cleared, rows)) = self.changes() else {
            return self.live.len();
        };
        if cleared {
            return Ok(rows.values().filter(|v| v.is_some()).count() as u64);
        }
        let mut n = self.live.len()?;
        for (k, v) in rows {
            let was = self.live.get(K::from_bytes(k))?.is_some();
            match (was, v.is_some()) {
                (false, true) => n += 1,
                (true, false) => n -= 1,
                _ => {}
            }
        }
        Ok(n)
    }
}

/// The bytes of a range bound, as redb encodes it.
fn bound_bytes<'k, K: Key + 'static, KR: Borrow<K::SelfType<'k>>>(b: Bound<&KR>) -> Bound<Vec<u8>> {
    b.map(|k| K::as_bytes(k.borrow()).as_ref().to_vec())
}

/// Whether bounds `lo` and `hi` hold no key (a `BTreeMap` range of them would panic).
fn empty_bounds(lo: &Bound<Vec<u8>>, hi: &Bound<Vec<u8>>) -> bool {
    match (lo, hi) {
        (Bound::Included(l), Bound::Included(h)) => l > h,
        (Bound::Included(l), Bound::Excluded(h))
        | (Bound::Excluded(l), Bound::Included(h))
        | (Bound::Excluded(l), Bound::Excluded(h)) => l >= h,
        _ => false,
    }
}

/// The overlay's rows of a range, in key order.
type MemRange<'a> = btree_map::Range<'a, Vec<u8>, Option<Vec<u8>>>;
/// A live row of a range.
type LiveRow<K, V> = (AccessGuard<'static, K>, AccessGuard<'static, V>);
/// An overlay row of a range: its key, and its value or a removal.
type MemRow<'a> = (&'a Vec<u8>, &'a Option<Vec<u8>>);

/// The rows of a [`ViewTable`] range, in key order from either end: the live range merged with
/// the overlay's rows of the same range. Without an overlay it is the live range itself.
pub(crate) struct ViewRange<'a, K: Key + 'static, V: Value + 'static> {
    /// None when the overlay empties the table.
    live: Option<redb::Range<'static, K, V>>,
    /// None without an overlay (the live range alone); `Some(None)` for an empty range.
    mem: Option<Option<MemRange<'a>>>,
    live_front: Option<LiveRow<K, V>>,
    live_back: Option<LiveRow<K, V>>,
    mem_front: Option<MemRow<'a>>,
    mem_back: Option<MemRow<'a>>,
}

impl<'a, K: Key + 'static, V: Value + 'static> ViewRange<'a, K, V> {
    fn live(range: redb::Range<'static, K, V>) -> ViewRange<'a, K, V> {
        ViewRange {
            live: Some(range),
            mem: None,
            live_front: None,
            live_back: None,
            mem_front: None,
            mem_back: None,
        }
    }

    /// The next live row from the front: the one held back, else the range's, else the one the
    /// back holds.
    fn live_next(&mut self) -> Option<Result<LiveRow<K, V>, StorageError>> {
        if let Some(row) = self.live_front.take() {
            return Some(Ok(row));
        }
        match self.live.as_mut().and_then(|l| l.next()) {
            Some(row) => Some(row),
            None => self.live_back.take().map(Ok),
        }
    }

    fn live_next_back(&mut self) -> Option<Result<LiveRow<K, V>, StorageError>> {
        if let Some(row) = self.live_back.take() {
            return Some(Ok(row));
        }
        match self.live.as_mut().and_then(|l| l.next_back()) {
            Some(row) => Some(row),
            None => self.live_front.take().map(Ok),
        }
    }

    fn mem_next(&mut self) -> Option<MemRow<'a>> {
        if let Some(row) = self.mem_front.take() {
            return Some(row);
        }
        let next = self.mem.as_mut().and_then(|m| m.as_mut()?.next());
        next.or_else(|| self.mem_back.take())
    }

    fn mem_next_back(&mut self) -> Option<MemRow<'a>> {
        if let Some(row) = self.mem_back.take() {
            return Some(row);
        }
        let next = self.mem.as_mut().and_then(|m| m.as_mut()?.next_back());
        next.or_else(|| self.mem_front.take())
    }

    /// The next merged row from one end: `back` picks the greater key, else the lesser. Of a
    /// key both hold, the overlay's row wins; an overlay removal yields nothing.
    fn merged(&mut self, back: bool) -> Option<Result<ViewItem<'a, K, V>, StorageError>> {
        loop {
            let live = match if back {
                self.live_next_back()
            } else {
                self.live_next()
            } {
                Some(Ok(row)) => Some(row),
                Some(Err(e)) => return Some(Err(e)),
                None => None,
            };
            let mem = if back {
                self.mem_next_back()
            } else {
                self.mem_next()
            };
            let (live, mem) = match (live, mem) {
                (None, None) => return None,
                (Some(l), None) => return Some(Ok((Guard::Live(l.0), Guard::Live(l.1)))),
                (None, Some(m)) => (None, m),
                (Some(l), Some(m)) => {
                    let order = K::compare(K::as_bytes(&l.0.value()).as_ref(), m.0);
                    let live_first = if back {
                        order == Ordering::Greater
                    } else {
                        order == Ordering::Less
                    };
                    if live_first {
                        // the overlay's row waits for the next call
                        if back {
                            self.mem_back = Some(m);
                        } else {
                            self.mem_front = Some(m);
                        }
                        return Some(Ok((Guard::Live(l.0), Guard::Live(l.1))));
                    }
                    if order == Ordering::Equal {
                        // the overlay's row stands for the live one
                        (None, m)
                    } else {
                        (Some(l), m)
                    }
                }
            };
            if let Some(l) = live {
                if back {
                    self.live_back = Some(l);
                } else {
                    self.live_front = Some(l);
                }
            }
            if let (k, Some(v)) = mem {
                return Some(Ok((Guard::Mem(k), Guard::Mem(v))));
            }
        }
    }
}

impl<'a, K: Key + 'static, V: Value + 'static> Iterator for ViewRange<'a, K, V> {
    type Item = Result<ViewItem<'a, K, V>, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.mem.is_none() {
            let row = self.live.as_mut()?.next()?;
            return Some(row.map(|(k, v)| (Guard::Live(k), Guard::Live(v))));
        }
        self.merged(false)
    }
}

impl<K: Key + 'static, V: Value + 'static> DoubleEndedIterator for ViewRange<'_, K, V> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.mem.is_none() {
            let row = self.live.as_mut()?.next_back()?;
            return Some(row.map(|(k, v)| (Guard::Live(k), Guard::Live(v))));
        }
        self.merged(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use redb::ReadableDatabase;

    const T: TableDefinition<&[u8], &[u8]> = TableDefinition::new("objects");

    /// A small deterministic generator (no clock, no global state).
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % n
        }
    }

    fn key(i: u64) -> Vec<u8> {
        vec![b'k', (i / 10) as u8, (i % 10) as u8]
    }

    /// A database whose `objects` table holds `live`, and an overlay of `objects` with
    /// `cleared` and `rows`.
    fn setup(
        live: &BTreeMap<Vec<u8>, Vec<u8>>,
        cleared: bool,
        rows: DeltaRows,
    ) -> (redb::Database, Arc<IndexOverlay>) {
        let database = redb::Builder::new()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .unwrap();
        let w = database.begin_write().unwrap();
        {
            let mut t = w.open_table(T).unwrap();
            for (k, v) in live {
                t.insert(&k[..], &v[..]).unwrap();
            }
        }
        w.commit().unwrap();
        let base = Location {
            segment: 0,
            offset: 0,
        };
        let mut o = IndexOverlay::new(IndexDelta::default(), base, None);
        o.own.insert(Tbl::Objects, (cleared, rows));
        (database, Arc::new(o))
    }

    type Row = (Vec<u8>, Vec<u8>);

    fn collect<'a>(
        it: impl Iterator<Item = Result<ViewItem<'a, &'static [u8], &'static [u8]>, StorageError>>,
    ) -> Vec<Row> {
        it.map(|r| {
            let (k, v) = r.unwrap();
            (k.value().to_vec(), v.value().to_vec())
        })
        .collect()
    }

    #[test]
    fn a_merged_table_reads_as_the_model() {
        let mut g = Lcg(7);
        for case in 0..400 {
            let mut live = BTreeMap::new();
            for _ in 0..g.next(12) {
                live.insert(key(g.next(40)), vec![b'l', g.next(9) as u8]);
            }
            let cleared = g.next(5) == 0;
            let mut rows = DeltaRows::new();
            for _ in 0..g.next(12) {
                let v = (g.next(3) != 0).then(|| vec![b'm', g.next(9) as u8]);
                rows.insert(key(g.next(40)), v);
            }
            // the model: the live rows, emptied when cleared, then the overlay's
            let mut model = if cleared {
                BTreeMap::new()
            } else {
                live.clone()
            };
            for (k, v) in &rows {
                match v {
                    Some(v) => model.insert(k.clone(), v.clone()),
                    None => model.remove(k),
                };
            }
            let (database, o) = setup(&live, cleared, rows);
            let txn = database.begin_read().unwrap();
            let view = IndexView::new(txn, Some(o));
            let t = view.table(T).unwrap();
            let all: Vec<Row> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            assert_eq!(collect(t.iter().unwrap()), all, "case {case}: forward");
            let mut back = all.clone();
            back.reverse();
            assert_eq!(collect(t.iter().unwrap().rev()), back, "case {case}: back");
            assert_eq!(t.len().unwrap(), model.len() as u64, "case {case}: len");
            for i in 0..40 {
                let got = t.get(&key(i)[..]).unwrap().map(|v| v.value().to_vec());
                assert_eq!(got.as_ref(), model.get(&key(i)), "case {case}: get {i}");
            }
            // a range from each side, and both ends met in the middle
            let (lo, hi) = (key(g.next(40)), key(g.next(40)));
            let want: Vec<Row> = all
                .iter()
                .filter(|(k, _)| *k >= lo && *k < hi)
                .cloned()
                .collect();
            assert_eq!(
                collect(t.range(&lo[..]..&hi[..]).unwrap()),
                want,
                "case {case}: range"
            );
            let want_incl: Vec<Row> = all
                .iter()
                .filter(|(k, _)| *k >= lo && *k <= hi)
                .cloned()
                .collect();
            assert_eq!(
                collect(t.range(&lo[..]..=&hi[..]).unwrap()),
                want_incl,
                "case {case}: inclusive range"
            );
            // both ends taken in turn meet once: the front's rows then the back's, reversed
            let mut it = t.iter().unwrap();
            let (mut front, mut back) = (vec![], vec![]);
            loop {
                let from_back = g.next(2) == 0;
                let step = if from_back { it.next_back() } else { it.next() };
                let Some(r) = step else { break };
                let (k, v) = r.unwrap();
                let row = (k.value().to_vec(), v.value().to_vec());
                if from_back {
                    back.push(row);
                } else {
                    front.push(row);
                }
            }
            back.reverse();
            front.extend(back);
            assert_eq!(front, all, "case {case}: both ends yield every row once");
        }
    }

    #[test]
    fn a_table_with_no_overlay_rows_reads_live() {
        let live = BTreeMap::from([(key(1), b"a".to_vec()), (key(2), b"b".to_vec())]);
        let (database, o) = setup(&live, false, DeltaRows::new());
        let view = IndexView::new(database.begin_read().unwrap(), Some(o));
        // `typed` is not in the overlay: a plain live table
        let typed: TableDefinition<&[u8], &[u8]> = TableDefinition::new("typed");
        let w = database.begin_write().unwrap();
        w.open_table(typed).unwrap();
        w.commit().unwrap();
        let view2 = IndexView::new(database.begin_read().unwrap(), view.overlay.clone());
        assert!(view2.table(typed).unwrap().over.is_none());
        let t = view.table(T).unwrap();
        assert_eq!(
            collect(t.iter().unwrap()),
            live.into_iter().collect::<Vec<_>>()
        );
    }
}
