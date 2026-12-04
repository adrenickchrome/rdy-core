//! rdy's QA gate: fixtures, the invariant checker, an MCP client with deadlines, the perf
//! workload and the gate report. The tests live in `tests/`, one test binary per area,
//! `tests/<area>/main.rs`.
pub mod chain_fixture;
pub mod check_fixture;
pub mod daemon;
pub mod disclosure_review;
pub mod edit_loop;
pub mod every_kind;
pub mod fixtures;
pub mod focus;
pub mod foreign_fixture;
pub mod gate_steps;
pub mod git_repo;
pub mod golden;
pub mod guide_bundle;
pub mod holdout;
pub mod http;
pub mod inbox;
pub mod instructions;
pub mod intake;
pub mod invariants;
pub mod landing_audit;
pub mod m3_audit;
pub mod mcp;
pub mod mcp_http;
pub mod packs;
pub mod perf;
pub mod platform;
pub mod publication_scenario;
pub mod reindex_check;
pub mod release_install;
pub mod release_keys;
pub mod release_notices;
pub mod release_preflight;
pub mod release_readme;
pub mod release_sample;
pub mod report;
pub mod retry;
pub mod seams;
pub mod signing;
pub mod site;
pub mod skip;
pub mod snapshot_delta_fixture;
pub mod soak;
pub mod swarm;
pub mod sync_hub;
pub mod sync_perf;
pub mod tensions;
pub mod test_hygiene;
pub mod user_ids;
pub mod wc;
pub mod wc_check;

/// The libtest name of the test fn `$f` in the calling file (see `fixtures::libtest_name`):
/// pass it to `--exact` when a test re-runs its own binary.
#[macro_export]
macro_rules! test_name {
    ($f:expr) => {
        $crate::fixtures::libtest_name(module_path!(), $f)
    };
}
