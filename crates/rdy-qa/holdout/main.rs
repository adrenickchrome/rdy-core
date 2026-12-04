//! The holdout scenarios: each states one invariant and checks it from a seed, in the nightly run
//! only. This target is not under `tests/` and needs the feature `holdout-tests`, so neither the
//! gate nor a workspace test run builds it. One `mod` line per scenario file.
//!
//! Replay a run with its seed:
//! `RDY_HOLDOUT_SEED=<n> cargo test -p rdy-qa --features holdout-tests --test holdout <name>`
use rdy_qa::holdout::{self, Rng};
use std::process::Command;

mod binding_and_races;
mod corruption_bounds;
mod crash_durability;
mod lock_drain;
mod windows_runtime;

/// Draws of every kind, from one generator.
fn draws(rng: &mut Rng) -> String {
    let drawn: Vec<(u64, usize, char)> = (0..32)
        .map(|_| (rng.next_u64(), rng.below(1000), *rng.pick(&['a', 'b', 'c'])))
        .collect();
    format!("holdout draws {drawn:?}")
}

/// The same seed gives the same draws: in this process, and in a second process that reads the
/// run's seed from its variable, as a replay does.
#[test]
fn hold_smoke_seed_replays() {
    const NAME: &str = "hold_smoke_seed_replays";
    const CHILD: &str = "RDY_HOLDOUT_SMOKE_CHILD";
    let mine = draws(&mut holdout::scenario(NAME));
    if std::env::var_os(CHILD).is_some() {
        println!("{mine}");
        return;
    }
    let run = holdout::seed();
    let again = draws(&mut Rng::new(holdout::scenario_seed(run, NAME)));
    assert_eq!(mine, again);
    // another scenario of the same run draws apart
    let other = draws(&mut Rng::new(holdout::scenario_seed(
        run,
        "hold_smoke_other",
    )));
    assert_ne!(mine, other);
    let out = Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", NAME, "--nocapture", "--test-threads", "1"])
        .env(holdout::SEED_VAR, run.to_string())
        .env(CHILD, "1")
        .output()
        .expect("the replay run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!("holdout seed {run}\n")),
        "{stderr}"
    );
    assert!(stdout.contains(&mine), "the replay drew apart:\n{stdout}");
}
