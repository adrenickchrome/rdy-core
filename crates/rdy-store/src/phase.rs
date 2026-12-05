//! An opt-in timer of named phases, for a profile of a path where the system's profiler may not
//! run. It is off unless a [`Recording`] is alive, and off it reads no clock: [`enter`] is then
//! one relaxed load. Nothing is logged, printed or stored.
//!
//! The switch is the process's. What is recorded is each thread's own: a thread reads its sums
//! with [`take`], so work that another thread does at the same time never joins them.
//!
//! A phase holds its own time only: while a phase entered inside it runs, the time is the inner
//! one's. So the sums of a thread never count a moment twice, and the sums of a phase and of
//! every phase inside it add up to the whole time the outer one was open.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The [`Recording`]s alive in the process.
static RECORDINGS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static THREAD: RefCell<Thread> = const { RefCell::new(Thread::new()) };
}

/// What one thread recorded.
struct Thread {
    /// The sums, in the order the phases were first entered.
    totals: Vec<Total>,
    /// The open phases, the innermost last.
    open: Vec<&'static str>,
    /// When the innermost open phase last started to run.
    since: Option<Instant>,
}

impl Thread {
    const fn new() -> Thread {
        Thread {
            totals: Vec::new(),
            open: Vec::new(),
            since: None,
        }
    }

    fn total(&mut self, name: &'static str) -> &mut Total {
        let i = match self.totals.iter().position(|t| t.name == name) {
            Some(i) => i,
            None => {
                self.totals.push(Total {
                    name,
                    elapsed: Duration::ZERO,
                    entered: 0,
                });
                self.totals.len() - 1
            }
        };
        &mut self.totals[i]
    }

    /// Adds the time since the last switch to the innermost open phase; the time runs again
    /// from now.
    fn charge(&mut self) {
        let now = Instant::now();
        if let (Some(&name), Some(since)) = (self.open.last(), self.since) {
            self.total(name).elapsed += now - since;
        }
        self.since = Some(now);
    }
}

/// The sum of one phase on one thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Total {
    pub name: &'static str,
    /// The time the phase was open and no phase inside it was.
    pub elapsed: Duration,
    /// How often it was entered.
    pub entered: u64,
}

/// The recorder is on, for the whole process, while this is alive.
#[derive(Debug)]
#[must_use = "the recorder is on only while this is alive"]
pub struct Recording(());

impl Drop for Recording {
    fn drop(&mut self) {
        RECORDINGS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Turns the recorder on until the returned [`Recording`] drops. Recordings may overlap.
pub fn record() -> Recording {
    RECORDINGS.fetch_add(1, Ordering::Relaxed);
    Recording(())
}

/// A phase of this thread, open until this drops.
#[derive(Debug)]
#[must_use = "the phase ends when this drops"]
pub struct Phase {
    /// Whether the recorder was on when the phase was entered.
    on: bool,
    /// A phase ends on the thread that entered it.
    thread: PhantomData<*const ()>,
}

/// Enters the phase `name` on this thread. With the recorder off it records nothing.
#[inline]
pub fn enter(name: &'static str) -> Phase {
    let on = RECORDINGS.load(Ordering::Relaxed) != 0;
    if on {
        THREAD.with_borrow_mut(|t| {
            t.charge();
            t.total(name).entered += 1;
            t.open.push(name);
        });
    }
    Phase {
        on,
        thread: PhantomData,
    }
}

impl Drop for Phase {
    #[inline]
    fn drop(&mut self) {
        if self.on {
            THREAD.with_borrow_mut(|t| {
                t.charge();
                t.open.pop();
            });
        }
    }
}

/// Runs `f` in the phase `name`.
#[inline]
pub fn time<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    let _phase = enter(name);
    f()
}

/// This thread's sums since the last take, in the order the phases were first entered; they
/// start again.
pub fn take() -> Vec<Total> {
    THREAD.with_borrow_mut(|t| std::mem::take(&mut t.totals))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The recorder's sums name the phases a thread entered while it was on, with how often;
    /// off, nothing is recorded. One test, since the switch is the process's.
    #[test]
    fn records_only_while_on_and_only_this_thread() {
        time("off", || ());
        assert_eq!(take(), []);
        let on = record();
        {
            let _outer = enter("outer");
            for _ in 0..2 {
                time("inner", || ());
            }
            std::thread::scope(|s| {
                s.spawn(|| time("elsewhere", || ()));
            });
        }
        let seen: Vec<(&str, u64)> = take().iter().map(|t| (t.name, t.entered)).collect();
        assert_eq!(seen, [("outer", 1), ("inner", 2)]);
        drop(on);
        time("off again", || ());
        assert_eq!(take(), []);
    }
}
