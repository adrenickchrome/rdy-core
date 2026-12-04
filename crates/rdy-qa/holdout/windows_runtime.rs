//! Holdout Family 6: Windows pipes and runtime limits. A platform seam gives the same answer
//! however often and however many callers ask it, and a failure of the host is never taken for
//! an answer of the work that met it.
//!
//! Two scenarios run on Windows alone; the one about host memory runs everywhere. Each draws its
//! counts, sizes and orders from its seed, and ends with every round that broke its invariant.

use rdy_engine::E_INTERNAL;
use rdy_engine::check::module_run::{
    Judgement, RuleBudget, judge_module, module_runs_on_this_thread_for_tests,
};
use rdy_engine::check::rules::{CompiledRuleTest, CompiledRules, compile_rule_specs};
use rdy_qa::holdout::{self, Rng};
use rdy_schema::{ModuleTest, PackSet, RuleInput, RuleSeverity, RuleTestSpec};
use std::process::Command;

/// `items` in a drawn order.
fn shuffled<T: Copy>(rng: &mut Rng, items: &[T]) -> Vec<T> {
    let mut left = items.to_vec();
    let mut drawn = Vec::with_capacity(left.len());
    while !left.is_empty() {
        drawn.push(left.swap_remove(rng.below(left.len())));
    }
    drawn
}

/// A number in `least..=most`.
fn between(rng: &mut Rng, least: usize, most: usize) -> usize {
    least + rng.below(most - least + 1)
}

/// How many probes of each kind ask a draining daemon.
#[cfg(windows)]
const PROBES: usize = 16;

/// How the probes of one batch ask.
#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
enum Probes {
    /// One after another, each ended before the next starts.
    InTurn,
    /// All at once.
    Together,
}

/// What each of [`PROBES`] probes of the project at `root` found.
#[cfg(windows)]
fn probe(root: &std::path::Path, how: Probes) -> Vec<Option<u32>> {
    match how {
        Probes::InTurn => (0..PROBES).map(|_| rdy_daemon::live_daemon(root)).collect(),
        Probes::Together => {
            let go = std::sync::Barrier::new(PROBES);
            std::thread::scope(|s| {
                let asking: Vec<_> = (0..PROBES)
                    .map(|_| {
                        s.spawn(|| {
                            go.wait();
                            rdy_daemon::live_daemon(root)
                        })
                    })
                    .collect();
                asking
                    .into_iter()
                    .map(|probe| probe.join().expect("a probe"))
                    .collect()
            })
        }
    }
}

/// A daemon whose store is gone and that cannot take its project's start lock keeps its endpoint
/// until its host says the drain has ended, so that a load still finds it. Until then every
/// liveness probe finds it, however many came before and however many ask at once: one miss lets
/// a load place a store beside a writer that still drains.
#[cfg(windows)]
#[test]
fn hold_win_every_probe_sees_a_draining_daemon() {
    use rdy_daemon::{Daemon, DaemonConfig, ExitReason, RunDir, live_daemon};
    use rdy_qa::daemon::{EchoHandler, Hosted, move_aside_under_daemon, short_tempdir};
    use rdy_store::start_lock::StartGuard;
    use std::sync::Arc;
    use std::time::Duration;

    const NAME: &str = "hold_win_every_probe_sees_a_draining_daemon";
    /// A hang guard, far past the drain of a daemon with no connection.
    const HANG: Duration = Duration::from_secs(120);
    let mut rng = holdout::scenario(NAME);
    let batches = shuffled(&mut rng, &[Probes::InTurn, Probes::Together]);

    let dir = short_tempdir();
    let root = dir.path();
    rdy_engine::Rdy::init(root, "rdy-standard")
        .expect("init the project")
        .close()
        .expect("close the project");
    let run = RunDir::of_project(root);
    let start_lock = || StartGuard::try_take(run.rdy_dir()).expect("the start lock");
    // the start lock a real start makes before its daemon binds, then lets go
    drop(start_lock().expect("a free start lock"));
    let rt = Hosted::rt();
    let (handle, serving) = rt.block_on(async {
        let mut config = DaemonConfig::new(run.clone(), "t".to_string());
        // one try at the start lock, and no wait
        config.start_timeout = Duration::ZERO;
        let mut daemon = Daemon::new(config, Arc::new(EchoHandler::default()));
        daemon.bind().await.expect("bind the daemon");
        let handle = daemon.handle();
        daemon.readiness().ready();
        (handle, tokio::spawn(daemon.run()))
    });
    let me = Some(std::process::id());
    assert_eq!(live_daemon(root), me, "a probe finds the serving daemon");

    // another holder keeps the start lock, so the check that sees the store gone keeps the
    // daemon's endpoint through the drain
    let held = start_lock().expect("a free start lock");
    let store = root.join(".rdy").join("store");
    assert!(
        move_aside_under_daemon(&store, &root.join("store-aside")),
        "nothing holds the store, so it moves"
    );
    assert!(handle.check_project(), "the check sees the store gone");
    let reason = rt
        .block_on(async { tokio::time::timeout(HANG, serving).await })
        .expect("the daemon returns")
        .expect("the daemon's task")
        .expect("the daemon's run");
    assert_eq!(reason, ExitReason::ProjectGone);
    assert!(
        run.recorded_socket().is_some() && run.pid_record().is_some(),
        "the draining daemon keeps its record and its pid file"
    );

    let mut broken = Vec::new();
    for how in &batches {
        let found = probe(root, *how);
        let missed: Vec<usize> = (0..found.len()).filter(|&n| found[n] != me).collect();
        if !missed.is_empty() {
            broken.push(format!(
                "{how:?}: {} of {PROBES} probes did not find the draining daemon, those \
                 numbered {missed:?}",
                missed.len()
            ));
        }
    }
    handle.drained();
    drop(held);
    assert_eq!(live_daemon(root), None, "the drain has ended");
    assert!(
        broken.is_empty(),
        "{NAME}, batches in the order {batches:?}:\n{}",
        broken.join("\n")
    );
}

/// Files whose clones write through the shared cursor while positioned calls run on other
/// clones.
#[cfg(windows)]
mod cursor {
    use super::between;
    use rdy_qa::holdout::Rng;
    use rdy_store::pio::{read_exact_at, write_all_at};
    use std::collections::BTreeSet;
    use std::fs::File;
    use std::io::{Seek, Write};
    use std::sync::Barrier;

    /// Where the slots of the positioned calls start: far past every record of the cursor.
    const SLOTS_AT: u64 = 1 << 22;

    /// Where the cursor of `file`, and of every clone of it, stands.
    pub fn at(file: &File) -> u64 {
        let mut file = file;
        file.stream_position().expect("the cursor")
    }

    fn clone(file: &File) -> File {
        file.try_clone().expect("a clone of the handle")
    }

    fn read(file: &File, offset: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        read_exact_at(file, &mut bytes, offset).expect("read the file");
        bytes
    }

    /// The drawn sizes of one round.
    #[derive(Debug)]
    struct Sizes {
        /// The bytes of one record of the cursor.
        record: usize,
        /// The clones that write at the cursor, and the records each writes in one step.
        writers: usize,
        records: usize,
        /// The clones that make positioned calls, the slots each owns, and its calls in one step.
        callers: usize,
        slots: usize,
        calls: usize,
        /// The bytes of one slot.
        slot: usize,
        /// The bytes the cursor stands at before the round's first step.
        start: usize,
    }

    impl Sizes {
        fn drawn(rng: &mut Rng) -> Sizes {
            Sizes {
                record: between(rng, 16, 128),
                writers: between(rng, 2, 4),
                records: between(rng, 100, 300),
                callers: between(rng, 2, 4),
                slots: between(rng, 2, 6),
                calls: between(rng, 100, 400),
                slot: between(rng, 16, 512),
                start: between(rng, 1, 4096),
            }
        }

        /// The bytes of every record of one step.
        fn span(&self) -> usize {
            self.writers * self.records * self.record
        }

        /// From one slot to the next. The room after a slot holds every record of a step, so a
        /// record that the cursor put there never reaches the next slot.
        fn stride(&self) -> u64 {
            (self.slot + self.span() + self.record) as u64
        }
    }

    /// One slot of the positioned calls, with the version of the bytes it holds.
    struct Slot {
        number: usize,
        offset: u64,
        version: u32,
    }

    impl Slot {
        fn bytes(&self, len: usize) -> Vec<u8> {
            let mut bytes = vec![(self.number as u32 * 31 + self.version) as u8 | 1; len];
            bytes[0] = 0xB0;
            bytes[1] = self.number as u8;
            bytes[2..6].copy_from_slice(&self.version.to_le_bytes());
            bytes
        }
    }

    /// Record `seq` of writer `writer` in step `step`: no byte of its head is another record's,
    /// and its first byte is not zero.
    fn record(step: u8, writer: usize, seq: usize, len: usize) -> Vec<u8> {
        let mut bytes = vec![(writer * 31 + seq) as u8 | 1; len];
        bytes[0] = step;
        bytes[1] = writer as u8;
        bytes[2..4].copy_from_slice(&(seq as u16).to_le_bytes());
        bytes
    }

    /// Runs at once, each on a clone of its own: `writers` clones that write the records of step
    /// `step` at the cursor, and one clone for each of `callers` that makes its drawn positioned
    /// calls on its own slots. Gives every positioned call that did not meet its own bytes.
    fn at_once(
        rng: &mut Rng,
        file: &File,
        sizes: &Sizes,
        step: u8,
        writers: usize,
        callers: &mut [Vec<Slot>],
    ) -> Vec<String> {
        // drawn before any thread starts: (slot, whether the call writes)
        let plans: Vec<Vec<(usize, bool)>> = callers
            .iter()
            .map(|slots| {
                (0..sizes.calls)
                    .map(|_| (rng.below(slots.len()), rng.below(2) == 0))
                    .collect()
            })
            .collect();
        let go = Barrier::new(writers + callers.len());
        let go = &go;
        std::thread::scope(|s| {
            for writer in 0..writers {
                let file = clone(file);
                s.spawn(move || {
                    go.wait();
                    for seq in 0..sizes.records {
                        (&file)
                            .write_all(&record(step, writer, seq, sizes.record))
                            .expect("a write at the cursor");
                    }
                });
            }
            let calling: Vec<_> = callers
                .iter_mut()
                .zip(plans)
                .map(|(slots, plan)| {
                    let file = clone(file);
                    s.spawn(move || {
                        let mut wrong = Vec::new();
                        go.wait();
                        for (n, writes) in plan {
                            let slot = &mut slots[n];
                            if writes {
                                slot.version += 1;
                                write_all_at(&file, &slot.bytes(sizes.slot), slot.offset)
                                    .expect("a positioned write");
                            } else if read(&file, slot.offset, sizes.slot) != slot.bytes(sizes.slot)
                            {
                                wrong.push(format!(
                                    "a positioned read of slot {} did not give its bytes",
                                    slot.number
                                ));
                            }
                        }
                        wrong
                    })
                })
                .collect();
            calling
                .into_iter()
                .flat_map(|c| c.join().expect("a caller"))
                .collect()
        })
    }

    /// The records of step `step` that stand whole in the pieces of `bytes`, as (writer, seq), in
    /// the order of the file; every other piece must be untouched. Err: a piece that is neither.
    fn records_in(bytes: &[u8], step: u8, sizes: &Sizes) -> Result<Vec<(usize, usize)>, String> {
        let mut found = Vec::new();
        for (n, piece) in bytes.chunks(sizes.record).enumerate() {
            if piece.iter().all(|b| *b == 0) {
                continue;
            }
            let whole = (piece.len() == sizes.record)
                .then(|| {
                    let writer = usize::from(piece[1]);
                    let seq = usize::from(u16::from_le_bytes([piece[2], piece[3]]));
                    (writer < sizes.writers
                        && seq < sizes.records
                        && piece == record(step, writer, seq, sizes.record))
                    .then_some((writer, seq))
                })
                .flatten();
            match whole {
                Some(r) => found.push(r),
                None => return Err(format!("piece {n} is no whole record and not untouched")),
            }
        }
        Ok(found)
    }

    /// Every slot that does not hold the bytes of its last positioned write.
    fn slots_wrong(file: &File, sizes: &Sizes, callers: &[Vec<Slot>]) -> Vec<String> {
        callers
            .iter()
            .flatten()
            .filter(|slot| read(file, slot.offset, sizes.slot) != slot.bytes(sizes.slot))
            .map(|slot| format!("slot {} lost its last positioned write", slot.number))
            .collect()
    }

    /// What the restriction allowed in the mixed step: records that the cursor put beside a slot,
    /// and records that a later write at a cursor put back then covered.
    #[derive(Default)]
    pub struct Moved {
        pub beside: usize,
        pub covered: usize,
        pub of: usize,
    }

    /// One round on a fresh file. Err: what broke.
    pub fn round(rng: &mut Rng) -> Result<Moved, String> {
        let sizes = Sizes::drawn(rng);
        let broke = |what: String| format!("{sizes:?}: {what}");
        let mut file = tempfile::tempfile().expect("a file");
        let count = sizes.callers * sizes.slots;
        file.set_len(SLOTS_AT + count as u64 * sizes.stride())
            .expect("size the file");
        let before: Vec<u8> = vec![0xA5; sizes.start];
        file.write_all(&before).expect("the bytes before the round");
        let mut callers: Vec<Vec<Slot>> = (0..sizes.callers)
            .map(|c| {
                (0..sizes.slots)
                    .map(|n| {
                        let number = c * sizes.slots + n;
                        Slot {
                            number,
                            offset: SLOTS_AT + number as u64 * sizes.stride(),
                            version: 0,
                        }
                    })
                    .collect()
            })
            .collect();
        for slot in callers.iter().flatten() {
            write_all_at(&file, &slot.bytes(sizes.slot), slot.offset).expect("fill a slot");
        }
        let mut cursor = sizes.start as u64;
        if at(&file) != cursor {
            return Err(broke("filling the slots moved the cursor".to_string()));
        }

        // positioned calls alone, at once on many clones: the cursor stays
        let mut wrong = at_once(rng, &file, &sizes, 1, 0, &mut callers);
        wrong.extend(slots_wrong(&file, &sizes, &callers));
        if at(&file) != cursor {
            wrong.push(format!(
                "positioned calls at once moved the cursor from {cursor} to {}",
                at(&file)
            ));
        }
        if !wrong.is_empty() {
            return Err(broke(wrong.join("; ")));
        }

        // writes at the cursor alone, at once on many clones: each record stands whole, once,
        // one after another, each writer's in its order
        at_once(rng, &file, &sizes, 2, sizes.writers, &mut []);
        let total = sizes.writers * sizes.records;
        let written = read(&file, cursor, sizes.span());
        let found = records_in(&written, 2, &sizes).map_err(broke)?;
        let distinct: BTreeSet<_> = found.iter().collect();
        let in_order = (0..sizes.writers).all(|w| {
            let seqs = found.iter().filter(|r| r.0 == w).map(|r| r.1);
            seqs.eq(0..sizes.records)
        });
        cursor += sizes.span() as u64;
        if found.len() != total || distinct.len() != total || !in_order || at(&file) != cursor {
            return Err(broke(format!(
                "writes at once: {} of {total} records, {} distinct, in order {in_order}, the \
                 cursor at {} and not {cursor}",
                found.len(),
                distinct.len(),
                at(&file)
            )));
        }

        // both at once. The documented restriction is the bound: a write at the cursor that runs
        // inside a positioned call may land after that call's range, and the cursor put back
        // may let a later write cover an earlier one. Nothing else moves: Windows runs one
        // operation at a time on a synchronous handle, so no write that began before the cursor
        // was put back moves it on after
        let earlier = read(&file, 0, usize::try_from(cursor).expect("a small offset"));
        let mut wrong = at_once(rng, &file, &sizes, 3, sizes.writers, &mut callers);
        wrong.extend(slots_wrong(&file, &sizes, &callers));
        let end = at(&file);
        if end < cursor
            || end > cursor + sizes.span() as u64
            || !(end - cursor).is_multiple_of(sizes.record as u64)
        {
            wrong.push(format!(
                "after both at once the cursor stands at {end}, no record's place from {cursor}"
            ));
        }
        if read(&file, 0, earlier.len()) != earlier {
            wrong.push("both at once changed bytes behind the cursor".to_string());
        }
        let mut found = records_in(&read(&file, cursor, sizes.span()), 3, &sizes).map_err(broke)?;
        let past = cursor + sizes.span() as u64;
        let unused = usize::try_from(SLOTS_AT - past).expect("a small range");
        if read(&file, past, unused).iter().any(|b| *b != 0) {
            wrong.push("a record landed past the cursor's last place".to_string());
        }
        let in_place = found.len();
        for slot in callers.iter().flatten() {
            let room = sizes.span() + sizes.record;
            let beside = read(&file, slot.offset + sizes.slot as u64, room);
            found.extend(records_in(&beside, 3, &sizes).map_err(broke)?);
        }
        let distinct: BTreeSet<_> = found.iter().collect();
        if distinct.len() != found.len() {
            wrong.push("a record of both at once stands in two places".to_string());
        }
        if !wrong.is_empty() {
            return Err(broke(wrong.join("; ")));
        }
        let moved = Moved {
            beside: found.len() - in_place,
            covered: total - found.len(),
            of: total,
        };

        // the use the restriction leaves open: no write at the cursor runs during a positioned
        // call. Clones taking turns keep the cursor exactly
        let handles = [clone(&file), clone(&file), clone(&file)];
        let mut cursor = end;
        for turn in 0..between(rng, 20, 100) {
            let handle = rng.pick(&handles);
            if rng.below(2) == 0 {
                let bytes = record(4, 0, turn, sizes.record);
                let mut writer = handle;
                writer.write_all(&bytes).expect("a write at the cursor");
                if read(rng.pick(&handles), cursor, sizes.record) != bytes {
                    return Err(broke(format!("turn {turn} did not write at the cursor")));
                }
                cursor += sizes.record as u64;
            } else {
                let slots = &mut callers[rng.below(sizes.callers)];
                let slot = &mut slots[rng.below(sizes.slots)];
                slot.version += 1;
                write_all_at(handle, &slot.bytes(sizes.slot), slot.offset)
                    .expect("a positioned write");
                if read(rng.pick(&handles), slot.offset, sizes.slot) != slot.bytes(sizes.slot) {
                    return Err(broke(format!("turn {turn} did not write its slot")));
                }
            }
            if at(&file) != cursor {
                return Err(broke(format!(
                    "turn {turn} left the cursor at {}, not {cursor}",
                    at(&file)
                )));
            }
        }
        Ok(moved)
    }
}

/// Clones of one handle share one cursor on Windows, where a positioned call moves it. Writes at
/// the cursor and the store's positioned calls on clones, at once, keep it: or, where they run
/// into each other, no more happens than the documented restriction of the positioned calls says.
/// Positioned calls alone never move it, writes alone lose and tear nothing, each positioned call
/// meets its own bytes, and clones that take turns keep it exactly.
#[cfg(windows)]
#[test]
fn hold_win_cloned_handle_keeps_its_cursor() {
    use std::io::Write;
    use std::os::windows::fs::FileExt;

    const NAME: &str = "hold_win_cloned_handle_keeps_its_cursor";
    let mut rng = holdout::scenario(NAME);
    // the premise: a positioned call of the system moves the cursor of every clone, so a cursor
    // that stays is the work of the store's calls
    let file = tempfile::tempfile().expect("a file");
    let other = file.try_clone().expect("a clone of the handle");
    let offset = between(&mut rng, 1, 1 << 16) as u64;
    let written = other
        .seek_write(&[1; 8], offset)
        .expect("a positioned write");
    assert_eq!(cursor::at(&file), offset + written as u64);

    let mut broken = Vec::new();
    for round in 0..between(&mut rng, 4, 8) {
        match cursor::round(&mut rng) {
            // how often the mix reached the restriction, kept in the run's output
            Ok(moved) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "{NAME} round {round}: of {} records written beside positioned calls, {} \
                     landed beside a slot and {} were covered",
                    moved.of,
                    moved.beside,
                    moved.covered
                );
            }
            Err(why) => broken.push(format!("round {round}: {why}")),
        }
    }
    assert!(broken.is_empty(), "{NAME}:\n{}", broken.join("\n"));
}

/// The system allocator, which refuses this thread's large requests while a scenario asks it to,
/// as a host with no memory left does. It refuses nothing until asked, and never another
/// thread's request.
mod host_memory {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    pub struct Host;

    thread_local! {
        /// The smallest request this thread is refused; `usize::MAX` refuses none.
        static REFUSE_FROM: Cell<usize> = const { Cell::new(usize::MAX) };
        /// The largest request refused since the last [`refusing_from`] began.
        static REFUSED: Cell<usize> = const { Cell::new(0) };
    }

    /// False when a request of `n` bytes is to be refused.
    fn admit(n: usize) -> bool {
        let from = REFUSE_FROM.try_with(Cell::get).unwrap_or(usize::MAX);
        if n < from {
            return true;
        }
        let _ = REFUSED.try_with(|r| r.set(r.get().max(n)));
        false
    }

    // SAFETY: every admitted call goes to `System` with the caller's arguments unchanged; a
    // refused one returns null, which `GlobalAlloc` allows for a failed allocation.
    #[allow(unsafe_code)]
    unsafe impl GlobalAlloc for Host {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if !admit(layout.size()) {
                return std::ptr::null_mut();
            }
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            if !admit(layout.size()) {
                return std::ptr::null_mut();
            }
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc_zeroed` requires.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: `ptr` came from `System` with `layout` (every allocation here is System's).
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            if !admit(new_size) {
                return std::ptr::null_mut();
            }
            // SAFETY: `ptr` came from `System` with `layout`; the caller's new size.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    /// Ends the refusals of this thread, on every way out.
    struct Restore;

    impl Drop for Restore {
        fn drop(&mut self) {
            REFUSE_FROM.with(|r| r.set(usize::MAX));
        }
    }

    /// `f`'s result with this thread's requests of `from` bytes and more refused while it runs,
    /// and the largest request refused (0: none).
    pub fn refusing_from<T>(from: usize, f: impl FnOnce() -> T) -> (T, usize) {
        REFUSED.with(|r| r.set(0));
        let restore = Restore;
        REFUSE_FROM.with(|r| r.set(from));
        let out = f();
        drop(restore);
        (out, REFUSED.with(Cell::get))
    }
}

#[global_allocator]
static HOST: host_memory::Host = host_memory::Host;

/// The bytes of one page of a check module's memory.
const PAGE: usize = 65_536;

/// The most pages a check module's memory may hold.
const PAGES_MAX: usize = 256;

/// The fewest pages a scenario's module grows by. The host's one request for them is larger
/// than any other request of a run, so refusing from this size refuses the growth alone.
const GROW_LEAST: usize = 32;

/// The message of a module whose `memory.grow` gave it -1.
const SAW_REFUSAL: &str = "memory.grow gave -1";

/// The export in which a module grows its memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grows {
    InAlloc,
    InCheck,
}

fn leb(mut v: u64) -> Vec<u8> {
    let mut out = vec![];
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
}

fn sleb(mut v: i64) -> Vec<u8> {
    let mut out = vec![];
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0) {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
}

fn vec_of(items: &[Vec<u8>]) -> Vec<u8> {
    [leb(items.len() as u64), items.concat()].concat()
}

fn section(id: u8, body: &[u8]) -> Vec<u8> {
    [vec![id], leb(body.len() as u64), body.to_vec()].concat()
}

fn name(s: &str) -> Vec<u8> {
    [leb(s.len() as u64), s.as_bytes().to_vec()].concat()
}

fn i32c(v: i32) -> Vec<u8> {
    [vec![0x41], sleb(i64::from(v))].concat()
}

/// A check module with one page of memory that grows it by `pages` in the export `grows`, keeps
/// what `memory.grow` gave it, and passes unless that was -1. With -1 it fails and says so.
fn grower(grows: Grows, pages: usize) -> Vec<u8> {
    const PASS: &str = r#"{"pass":true}"#;
    let fail = format!(r#"{{"pass":false,"message":"{SAW_REFUSAL}"}}"#);
    // where the module keeps what memory.grow gave, and where its two outputs stand
    const KEPT: i32 = 8;
    const PASS_AT: i32 = 16;
    const FAIL_AT: i32 = 64;
    let pages = i32::try_from(pages).expect("a page count");
    // store(KEPT, memory.grow(pages))
    let grow = [i32c(KEPT), i32c(pages), vec![0x40, 0x00, 0x36, 0x02, 0x00]].concat();
    let grow_in = |export: Grows| {
        if grows == export {
            grow.clone()
        } else {
            vec![]
        }
    };
    // an output's place in the high half of the result, its length in the low half
    let output = |at: i32, len: usize| [vec![0x42], sleb((i64::from(at) << 32) | len as i64)];
    let alloc = [grow_in(Grows::InAlloc), i32c(1024)].concat();
    let check = [
        grow_in(Grows::InCheck),
        output(FAIL_AT, fail.len()).concat(),
        output(PASS_AT, PASS.len()).concat(),
        // select the first when the kept value is -1
        i32c(KEPT),
        vec![0x28, 0x02, 0x00],
        i32c(-1),
        vec![0x46, 0x1b],
    ]
    .concat();
    let body = |code: Vec<u8>| {
        // no locals
        let inner = [vec![0], code, vec![0x0b]].concat();
        [leb(inner.len() as u64), inner].concat()
    };
    let data = |at: i32, bytes: &str| {
        [
            vec![0x00],
            i32c(at),
            vec![0x0b],
            leb(bytes.len() as u64),
            bytes.as_bytes().to_vec(),
        ]
        .concat()
    };
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    let types = [
        vec![0x60, 1, 0x7f, 1, 0x7f],
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7e],
    ];
    out.extend(section(1, &vec_of(&types)));
    out.extend(section(3, &vec_of(&[leb(0), leb(1)])));
    // one memory of one page, with no maximum of its own
    out.extend(section(5, &vec_of(&[vec![0x00, 0x01]])));
    let exports = [
        [name("memory"), vec![2, 0]].concat(),
        [name("rdy_alloc"), vec![0, 0]].concat(),
        [name("rdy_check_v1"), vec![0, 1]].concat(),
    ];
    out.extend(section(7, &vec_of(&exports)));
    out.extend(section(10, &vec_of(&[body(alloc), body(check)])));
    out.extend(section(
        11,
        &vec_of(&[data(PASS_AT, PASS), data(FAIL_AT, &fail)]),
    ));
    out
}

/// [`grower`] as the one rule of a prepared pack, with an empty verdict cache.
fn prepared(grows: Grows, pages: usize) -> CompiledRules {
    let pack = PackSet::with_builtin()
        .resolve("rdy-standard")
        .expect("the standard pack");
    let spec = RuleInput {
        name: "grow".into(),
        select: "type = section".into(),
        test: RuleTestSpec::Module(ModuleTest {
            module: grower(grows, pages),
            args: None,
            depth: None,
        }),
        severity: RuleSeverity::Blocking,
        message: "m".into(),
        fix: "f".into(),
    };
    compile_rule_specs(&pack, &[spec]).expect("compile the module")
}

/// The rule's judgement of the block whose input is `input`, or the error's code and text.
fn judge(
    rules: &CompiledRules,
    budget: &mut RuleBudget,
    input: Vec<u8>,
) -> Result<Judgement, (String, String)> {
    let CompiledRuleTest::Module(module) = &rules.rules()[0].test else {
        panic!("the rule is a module rule");
    };
    judge_module("grow", module, rules.cache(), budget, || Some(input))
        .map_err(|e| (e.code.to_string(), e.to_string()))
}

/// The judgement of a module that saw -1.
fn saw_refusal() -> Judgement {
    Judgement::Fail {
        message: Some(SAW_REFUSAL.to_string()),
        fix: None,
    }
}

/// One block judged while the host has no memory for the module's growth, then the same block
/// judged again with the memory back. Err: how the invariant broke.
fn host_memory_round(grows: Grows, pages: usize, input: &[u8]) -> Result<(), String> {
    let rules = prepared(grows, pages);
    let mut budget = RuleBudget::new();
    let whole = budget.remaining();
    // first, so that no earlier verdict can answer for it
    let (answer, refused) = host_memory::refusing_from(GROW_LEAST * PAGE, || {
        judge(&rules, &mut budget, input.to_vec())
    });
    assert!(
        refused >= (1 + pages) * PAGE,
        "the host refused the growth to {} pages; the largest refusal: {refused} bytes",
        1 + pages
    );
    let mut broken = Vec::new();
    match &answer {
        Err((code, _)) if code == E_INTERNAL => {}
        other => broken.push(format!("it gave no host fault but {other:?}")),
    }
    let charged = whole - budget.remaining();
    if charged != 0 {
        broken.push(format!("it charged the rule {charged} fuel"));
    }
    let runs = module_runs_on_this_thread_for_tests();
    let again = judge(&rules, &mut RuleBudget::new(), input.to_vec());
    let ran = module_runs_on_this_thread_for_tests() - runs;
    if again != Ok(Judgement::Pass) || ran != 1 {
        broken.push(format!(
            "with the memory back the same block gave {again:?} after {ran} runs, not a pass \
             from a run of its own"
        ));
    }
    if broken.is_empty() {
        Ok(())
    } else {
        Err(broken.join("; "))
    }
}

/// The rounds of [`hold_win_host_out_of_memory_is_a_typed_error`], in the process that the
/// refusals may end.
fn host_memory_rounds(name: &str) {
    let mut rng = holdout::scenario(name);
    let mut broken = Vec::new();
    for grows in shuffled(&mut rng, &[Grows::InAlloc, Grows::InCheck]) {
        // the premises: with memory to give, the growth passes; past the sandbox's own cap the
        // guest sees -1, as the sandbox means it to
        let pages = between(&mut rng, GROW_LEAST, PAGES_MAX - 1);
        let judged = |pages| judge(&prepared(grows, pages), &mut RuleBudget::new(), vec![1]);
        assert_eq!(judged(pages), Ok(Judgement::Pass), "{grows:?}, {pages}");
        let over = between(&mut rng, PAGES_MAX, 2 * PAGES_MAX);
        assert_eq!(judged(over), Ok(saw_refusal()), "{grows:?}, {over}");
        for _ in 0..between(&mut rng, 2, 5) {
            let pages = between(&mut rng, GROW_LEAST, PAGES_MAX - 1);
            let input = rng.next_u64().to_le_bytes()[..between(&mut rng, 1, 8)].to_vec();
            if let Err(why) = host_memory_round(grows, pages, &input) {
                broken.push(format!("{grows:?}, grown by {pages} pages: {why}"));
            }
        }
    }
    assert!(broken.is_empty(), "{name}:\n{}", broken.join("\n"));
}

/// A host that cannot give a check module the memory its `memory.grow` asks for ends the read
/// with a typed error: the guest never sees -1 for it, nothing is charged or cached, and the
/// process lives.
#[test]
fn hold_win_host_out_of_memory_is_a_typed_error() {
    const NAME: &str = "hold_win_host_out_of_memory_is_a_typed_error";
    const CHILD: &str = "RDY_HOLDOUT_HOST_MEMORY_CHILD";
    const HELD: &str = "holdout host memory: every round held";
    if std::env::var_os(CHILD).is_some() {
        host_memory_rounds(NAME);
        println!("{HELD}");
        return;
    }
    // a process of its own: an allocation that cannot fail ends the process that meets the
    // refusal, which is itself a break of the invariant
    let module = module_path!()
        .split_once("::")
        .expect("a module of the target")
        .1;
    let out = Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", &format!("{module}::{NAME}")])
        .args(["--nocapture", "--test-threads", "1"])
        .env(holdout::SEED_VAR, holdout::seed().to_string())
        .env(CHILD, "1")
        .output()
        .expect("the run under a refusing allocator");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains(HELD),
        "{NAME}: the run under a refusing allocator ended with {}\n{stdout}\n{stderr}",
        out.status
    );
}
