//! Test support: this thread's count of the store's durable syncs, and of the files the store
//! opens or creates while it appends. A test reads [`durable_counts`] before and after a call
//! and compares the difference ([`DurableCounts::since`]): a cost bound counted, never timed.
//!
//! - A file sync is each `sync_all` or `sync_data` the store makes of a file (on Apple targets
//!   std makes both a full fsync, `F_FULLFSYNC`).
//! - A directory sync is each flush of [`crate::pio::sync_dir`] and [`crate::pio::sync_open_dir`].
//! - An index commit is each commit of the derived index with durability (redb's `Immediate`).
//! - The opens and creates are those of the segment files (a roll, a truncation, a quarantine
//!   copy, the sync of written segments), of the files [`crate::fsutil`] writes and of the
//!   directories the store flushes. Reads of the log and of the index are not counted.
//!
//! The counts are kept per thread and cost one thread-local add per counted call.

use std::cell::Cell;
use std::fs::File;
use std::io;

/// One thread's counts, from the start of the thread.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DurableCounts {
    /// File syncs (`sync_all`, `sync_data`).
    pub file_syncs: u64,
    /// Directory flushes.
    pub dir_syncs: u64,
    /// Index commits with durability.
    pub index_commits: u64,
    /// Files and directories opened.
    pub opened: u64,
    /// Files created.
    pub created: u64,
}

impl DurableCounts {
    const ZERO: DurableCounts = DurableCounts {
        file_syncs: 0,
        dir_syncs: 0,
        index_commits: 0,
        opened: 0,
        created: 0,
    };

    /// Every durable sync: the file syncs, the directory flushes and the durable index commits.
    pub fn syncs(&self) -> u64 {
        self.file_syncs + self.dir_syncs + self.index_commits
    }

    /// What was counted after `before` was read.
    pub fn since(&self, before: &DurableCounts) -> DurableCounts {
        DurableCounts {
            file_syncs: self.file_syncs - before.file_syncs,
            dir_syncs: self.dir_syncs - before.dir_syncs,
            index_commits: self.index_commits - before.index_commits,
            opened: self.opened - before.opened,
            created: self.created - before.created,
        }
    }
}

thread_local! {
    static COUNTS: Cell<DurableCounts> = const { Cell::new(DurableCounts::ZERO) };
}

/// This thread's counts so far.
#[doc(hidden)]
pub fn durable_counts() -> DurableCounts {
    COUNTS.with(Cell::get)
}

fn add(f: impl FnOnce(&mut DurableCounts)) {
    COUNTS.with(|c| {
        let mut n = c.get();
        f(&mut n);
        c.set(n);
    });
}

/// `f.sync_all()`, counted when it succeeds.
pub(crate) fn sync_all(f: &File) -> io::Result<()> {
    f.sync_all()?;
    add(|n| n.file_syncs += 1);
    Ok(())
}

/// `f.sync_data()`, counted when it succeeds.
pub(crate) fn sync_data(f: &File) -> io::Result<()> {
    f.sync_data()?;
    add(|n| n.file_syncs += 1);
    Ok(())
}

/// Counts one directory flush.
pub(crate) fn dir_synced() {
    add(|n| n.dir_syncs += 1);
}

/// Counts one index commit with durability.
pub(crate) fn index_committed() {
    add(|n| n.index_commits += 1);
}

/// Counts one file or directory opened.
pub(crate) fn opened() {
    add(|n| n.opened += 1);
}

/// Counts one file created.
pub(crate) fn created() {
    add(|n| n.created += 1);
}
