//! One read transaction that a thread holds over one index ([`Index::hold_read`]): until the
//! hold ends, every query the thread makes through a handle of that index reads in it. The
//! parts of one read then see one state of the index, and the read meets the writer's locks of
//! the index once instead of once a part.
//!
//! A hold serves only while no removal has applied since it began: the removal erases payloads
//! after its rows are written, and a transaction from before it does not see those rows. A query
//! after one begins a transaction of its own, as without a hold.
//!
//! Only a read holds one: a thread that writes the index while it holds one would not read its
//! write back.

use super::{Index, IndexCore};
use crate::error::StoreError;
use redb::ReadTransaction;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

thread_local! {
    static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

/// The read transaction a thread holds, and what it serves.
struct Held {
    /// Declared before `core`, so the transaction ends while its database is open.
    txn: Arc<ReadTransaction>,
    core: Arc<IndexCore>,
    /// The removal epoch of the index's store, and its value as the transaction began.
    epoch: Arc<AtomicU64>,
    began: u64,
}

/// A hold of one read transaction of an index ([`crate::StoreReader::hold_index_read`]), until
/// it drops. It stays on the thread that took it, and holds drop in the reverse of the order
/// they were taken in.
#[must_use = "the transaction is held only until this drops"]
pub struct HeldRead {
    /// The hold this one was taken under, which stands again when this one drops.
    previous: Option<Held>,
    thread: PhantomData<*const ()>,
}

impl Drop for HeldRead {
    fn drop(&mut self) {
        let previous = self.previous.take();
        // the ended hold is dropped once the cell is free again
        drop(HELD.with(|h| h.replace(previous)));
    }
}

impl Index {
    /// The transaction this thread holds over this index, if it holds one that still serves.
    pub(super) fn held_read(&self) -> Option<Arc<ReadTransaction>> {
        HELD.with(|h| {
            let h = h.borrow();
            let held = h.as_ref()?;
            (Arc::ptr_eq(&held.core, &self.core)
                && held.epoch.load(Ordering::Acquire) == held.began)
                .then(|| Arc::clone(&held.txn))
        })
    }

    /// Holds one read transaction of this index for the calling thread until the guard drops:
    /// the one it holds already, if that still serves, else one begun now. `epoch` is the
    /// removal epoch of the index's store.
    pub(crate) fn hold_read(&self, epoch: &Arc<AtomicU64>) -> Result<HeldRead, StoreError> {
        // read before the transaction begins: a removal in between ends the hold
        let began = epoch.load(Ordering::Acquire);
        let txn = match self.held_read() {
            Some(txn) => txn,
            None => Arc::new(self.begin_read()?),
        };
        let held = Held {
            txn,
            core: Arc::clone(&self.core),
            epoch: Arc::clone(epoch),
            began,
        };
        Ok(HeldRead {
            previous: HELD.with(|h| h.replace(Some(held))),
            thread: PhantomData,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::Index;
    use crate::segment::Location;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn at(offset: u64) -> Location {
        Location { segment: 0, offset }
    }

    fn upto(index: &Index) -> Location {
        index.indexed_upto().unwrap()
    }

    #[test]
    fn r67038_a_held_read_serves_its_thread_until_a_removal_or_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(&dir.path().join("index.redb")).unwrap();
        index.apply(&[], at(1)).unwrap();
        let epoch = Arc::new(AtomicU64::new(0));
        let held = index.hold_read(&epoch).unwrap();
        index.apply(&[], at(2)).unwrap();
        let begun = index.read_transactions();
        assert_eq!(upto(&index), at(1), "the held transaction");
        assert_eq!(upto(&index), at(1), "again");
        assert_eq!(index.read_transactions(), begun);
        // the hold is its thread's alone
        std::thread::scope(|s| {
            s.spawn(|| assert_eq!(upto(&index), at(2), "another thread"));
        });
        // another index is not served by it
        let other = Index::open(&dir.path().join("other.redb")).unwrap();
        assert_eq!(upto(&other), at(0));
        {
            let _again = index.hold_read(&epoch).unwrap();
            assert_eq!(upto(&index), at(1), "a hold under a hold shares it");
        }
        assert_eq!(upto(&index), at(1), "the first hold stands");
        // a removal applied since the hold began: its rows must be read
        epoch.store(1, Ordering::Release);
        assert_eq!(upto(&index), at(2), "after a removal");
        epoch.store(0, Ordering::Release);
        drop(held);
        index.apply(&[], at(3)).unwrap();
        assert_eq!(upto(&index), at(3), "after the hold");
    }
}
