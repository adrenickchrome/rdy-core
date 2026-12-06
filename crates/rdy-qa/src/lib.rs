//! rdy's QA gate: fixtures, the invariant checker, an MCP client with deadlines, the perf
//! workload and the gate report. The tests live in `tests/`, one test binary per area,
//! `tests/<area>/main.rs`.
//!
//! Without the `qa` feature only the modules of the two release tools build: release_install and
//! release_notices and what they reach (release_keys, platform, mcp, daemon, fixtures, instructions,
//! intake, edit_loop, tensions, and through platform, seams and soak). Every other module is `qa`.
#[cfg(feature = "qa")]
pub mod chain_fixture;
#[cfg(feature = "qa")]
pub mod check_fixture;
pub mod daemon;
#[cfg(feature = "qa")]
pub mod disclosure_review;
pub mod edit_loop;
#[cfg(feature = "qa")]
pub mod every_kind;
pub mod fixtures;
#[cfg(feature = "qa")]
pub mod focus;
#[cfg(feature = "qa")]
pub mod foreign_fixture;
#[cfg(feature = "qa")]
pub mod gate_steps;
#[cfg(feature = "qa")]
pub mod git_repo;
#[cfg(feature = "qa")]
pub mod golden;
#[cfg(feature = "qa")]
pub mod guide_bundle;
#[cfg(feature = "qa")]
pub mod holdout;
#[cfg(feature = "qa")]
pub mod http;
#[cfg(feature = "qa")]
pub mod inbox;
pub mod instructions;
pub mod intake;
#[cfg(feature = "qa")]
pub mod invariants;
#[cfg(feature = "qa")]
pub mod landing_audit;
#[cfg(feature = "qa")]
pub mod m3_audit;
pub mod mcp;
#[cfg(feature = "qa")]
pub mod mcp_http;
#[cfg(feature = "qa")]
pub mod packs;
#[cfg(feature = "qa")]
pub mod perf;
pub mod platform;
#[cfg(feature = "qa")]
pub mod publication_scenario;
#[cfg(feature = "qa")]
pub mod reindex_check;
pub mod release_install;
pub mod release_keys;
pub mod release_notices;
#[cfg(feature = "qa")]
pub mod release_preflight;
#[cfg(feature = "qa")]
pub mod release_readme;
#[cfg(feature = "qa")]
pub mod release_sample;
#[cfg(feature = "qa")]
pub mod report;
#[cfg(feature = "qa")]
pub mod retry;
pub mod seams;
#[cfg(feature = "qa")]
pub mod signing;
#[cfg(feature = "qa")]
pub mod site;
#[cfg(feature = "qa")]
pub mod skip;
#[cfg(feature = "qa")]
pub mod snapshot_delta_fixture;
pub mod soak;
#[cfg(feature = "qa")]
pub mod swarm;
#[cfg(feature = "qa")]
pub mod sync_hub;
#[cfg(feature = "qa")]
pub mod sync_perf;
pub mod tensions;
#[cfg(feature = "qa")]
pub mod test_hygiene;
#[cfg(feature = "qa")]
pub mod user_ids;
#[cfg(feature = "qa")]
pub mod wc;
#[cfg(feature = "qa")]
pub mod wc_check;

/// The libtest name of the test fn `$f` in the calling file (see `fixtures::libtest_name`):
/// pass it to `--exact` when a test re-runs its own binary.
#[macro_export]
macro_rules! test_name {
    ($f:expr) => {
        $crate::fixtures::libtest_name(module_path!(), $f)
    };
}
