//! The seed of a holdout run. A holdout scenario (`crates/rdy-qa/holdout/`) draws its offsets,
//! kill points, orders and counts here, so one number replays a failure:
//! `RDY_HOLDOUT_SEED=<n> cargo test -p rdy-qa --features holdout-tests --test holdout <name>`.

use std::ffi::OsStr;
use std::io::Write;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// The variable that names the seed of a run.
pub const SEED_VAR: &str = "RDY_HOLDOUT_SEED";

/// The seed of this run: [`SEED_VAR`], else one drawn from the clock and the process id. Every
/// call gives the same number, and the first prints `holdout seed <n>`.
///
/// # Panics
/// When [`SEED_VAR`] holds a value that is no seed: a replay never runs another seed.
pub fn seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| {
        let clock = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let var = std::env::var_os(SEED_VAR);
        let seed =
            seed_from(var.as_deref(), clock, std::process::id()).unwrap_or_else(|e| panic!("{e}"));
        say(&format!("holdout seed {seed}"));
        seed
    })
}

/// The generator of the scenario `name` (its test fn's name) in this run. Prints the scenario's
/// own seed with its name and the command that replays it.
pub fn scenario(name: &str) -> Rng {
    let run = seed();
    say(&scenario_line(run, name));
    Rng::new(scenario_seed(run, name))
}

/// The seed of the scenario `name` in the run seeded `run`. It depends on nothing else, so a run
/// of one scenario draws what the whole run drew for it.
pub fn scenario_seed(run: u64, name: &str) -> u64 {
    // FNV-1a of the name, mixed with the run's seed
    let name = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    Rng::new(run ^ name).next_u64()
}

/// SplitMix64, as in the swarm scripts (`crate::swarm::script`): small, seeded, no new crate.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number in `0..n`.
    ///
    /// # Panics
    /// When `n` is 0.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    /// One of `items`.
    ///
    /// # Panics
    /// When `items` is empty.
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// The run's seed from the value of [`SEED_VAR`], or with none from `clock` and `pid`.
fn seed_from(var: Option<&OsStr>, clock: u128, pid: u32) -> Result<u64, String> {
    match var {
        Some(v) => v.to_str().and_then(|v| v.parse().ok()).ok_or_else(|| {
            format!(
                "{SEED_VAR} is not a whole number from 0 to {}: {v:?}",
                u64::MAX
            )
        }),
        // the clock's low bits change fastest; the process id sits above them
        None => Ok(Rng::new(clock as u64 ^ (u64::from(pid) << 32)).next_u64()),
    }
}

/// The line a scenario prints.
fn scenario_line(run: u64, name: &str) -> String {
    format!(
        "holdout {name}: scenario seed {}; replay: {SEED_VAR}={run} cargo test -p rdy-qa \
         --features holdout-tests --test holdout {name}",
        scenario_seed(run, name)
    )
}

/// Writes `line` to stderr by a direct write: libtest keeps the print macros of a test, and drops
/// them when it passes.
fn say(line: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r6706_holdout_rng_is_splitmix64() {
        let mut r = Rng::new(0);
        assert_eq!(
            [r.next_u64(), r.next_u64(), r.next_u64()],
            [
                0xe220_a839_7b1d_cdaf,
                0x6e78_9e6a_a1b9_65f4,
                0x06c4_5d18_8009_454f
            ]
        );
    }

    #[test]
    fn r6706_holdout_draws_stay_in_range() {
        let mut r = Rng::new(7);
        let items = [10, 20, 30];
        let mut seen = [false; 5];
        let mut picked = std::collections::BTreeSet::new();
        for _ in 0..500 {
            seen[r.below(5)] = true;
            picked.insert(*r.pick(&items));
        }
        assert_eq!(seen, [true; 5]);
        assert_eq!(picked.into_iter().collect::<Vec<_>>(), items);
        assert_eq!(r.below(1), 0);
    }

    #[test]
    fn r6706_holdout_seed_is_the_variable_else_drawn() {
        assert_eq!(seed_from(Some("42".as_ref()), 1, 2), Ok(42));
        assert_eq!(
            seed_from(Some("18446744073709551615".as_ref()), 1, 2),
            Ok(u64::MAX)
        );
        // with none, the clock and the process id both change the draw
        let drawn = seed_from(None, 1_000, 2).unwrap();
        assert_eq!(seed_from(None, 1_000, 2), Ok(drawn));
        assert_ne!(seed_from(None, 1_001, 2), Ok(drawn));
        assert_ne!(seed_from(None, 1_000, 3), Ok(drawn));
        // a value that is no seed is refused by name, never replaced by a draw
        for bad in ["", "x", "-1", "18446744073709551616"] {
            assert_eq!(
                seed_from(Some(bad.as_ref()), 1, 2),
                Err(format!(
                    "RDY_HOLDOUT_SEED is not a whole number from 0 to {}: {bad:?}",
                    u64::MAX
                )),
            );
        }
    }

    #[test]
    fn r6706_holdout_scenario_seeds_differ_by_run_and_name() {
        let a = scenario_seed(1, "hold_crash_a");
        assert_eq!(scenario_seed(1, "hold_crash_a"), a);
        assert_ne!(scenario_seed(2, "hold_crash_a"), a);
        assert_ne!(scenario_seed(1, "hold_crash_b"), a);
    }

    #[test]
    fn r6706_holdout_scenario_line_names_the_replay() {
        assert_eq!(
            scenario_line(5, "hold_lock_a"),
            format!(
                "holdout hold_lock_a: scenario seed {}; replay: RDY_HOLDOUT_SEED=5 cargo test \
                 -p rdy-qa --features holdout-tests --test holdout hold_lock_a",
                scenario_seed(5, "hold_lock_a")
            )
        );
    }
}
