//! `cargo qa`: the full regression and hardening gate, with a report in `target/qa/`.
use clap::Parser;
use rdy_qa::gate_steps::{
    Allowances, AreaEnv, BINARY_JOBS, BUILD_STEP, CEILING_FACTOR, ChildOutput, Clock,
    HEAVY_TEST_THREADS_VAR, Lints, PYTHON_CI_GATE, PoolCheck, SERIAL_AREAS, StagePlan, Stages,
    TestBinary, TestExe, UNBOUNDED, UNBUDGETED_BINARY_DEADLINE, area_test_args, budget_row,
    build_steps, cargo, deadline_line, discover_command, finish_guarded_listing, gate_exit,
    heavy_jobs, heavy_test_threads, is_heavy, isolate_area_person, launch_area, not_started,
    on_real_disk, over_target_row, parse_test_binaries, pool_order, probe_envs, run_areas,
    run_areas_checked, run_bounded, run_stage, stale_units, start_guarded_listing,
};
use rdy_qa::perf::{self, Baseline, Measure};
use rdy_qa::report::{self, Area, Gate, Report, StageRecord, Timing};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "qa-gate", about = "rdy's regression and hardening gate")]
struct Args {
    /// Multiply proptest case counts by 10 and run the slow sweeps (before a milestone).
    #[arg(long)]
    deep: bool,
    /// Narrow the run to one area. `perf`: the locked fetch (`cargo fetch --locked`), the release
    /// build and the perf tier only. Any other area (model, store, schema, engine, io, mcp, cli,
    /// render, ...): the locked fetch (`cargo fetch --locked`), the release build, fmt, clippy,
    /// the workspace tests, that area's rdy-qa test binary (`tests/<area>/main.rs`), the rdy-qa
    /// unit tests and the perf tier (unless --skip-perf).
    #[arg(long, value_name = "AREA")]
    only: Option<String>,
    /// Skip the perf-regression tier.
    #[arg(long)]
    skip_perf: bool,
    /// Rewrite this machine class's perf baseline (after an intended performance change).
    #[arg(long)]
    rebaseline: bool,
    /// Fail a test whose prerequisite is missing (Node, a case-insensitive filesystem, a
    /// non-root user) instead of letting it skip. Sets `RDY_QA_REQUIRE_ALL=1` on the test runs.
    #[arg(long)]
    require_all: bool,
    /// Run one crate's tests or one rdy-qa area, with only the builds they need: no fmt, clippy,
    /// workspace tests, perf or report file. `<crate|area>[::<filter>]`; for a crate, a first
    /// filter segment that names a test target (`tests/<name>.rs`) runs that target alone.
    /// Fails when no test matches, and ends with the replay command.
    #[arg(long, value_name = "CRATE|AREA[::FILTER]", conflicts_with_all = ["only", "rebaseline", "skip_perf"])]
    focus: Option<String>,
    /// Run every stage even after a failure. By default a failed step skips the steps that need
    /// it (each shows `SKIPPED (after <step> failed)`), so a broken build does not run the tests.
    #[arg(long)]
    all_stages: bool,
    /// Put every test child's temporary files in this directory (a RAM disk or tmpfs): it sets
    /// `TMPDIR` (Unix) or `TEMP` and `TMP` (Windows), and `RDY_QA_SHORT_TMP`. The binaries in
    /// `REAL_DISK_BINARIES` keep the real temp directory. The directory must exist.
    #[arg(long, value_name = "DIR")]
    tmp_root: Option<PathBuf>,
    /// The test tier. `release`: the run a release reads; fmt, clippy and the Python CI tests
    /// run on Linux only, each test binary's time is checked against its allowance in
    /// `gate-allowances.json`, the tests of the nightly tier are not built, and the perf tier
    /// does not run (except for `--only perf`). `nightly`: every test of both tiers
    /// (`--features nightly-tests`) and the perf tier, and each binary's nightly-only count is
    /// checked against `gate-allowances.json`.
    #[arg(long, value_enum)]
    tier: Option<Tier>,
    /// The run's time target in seconds, the builds included; required with `--tier release`.
    /// A run past it finishes: the report adds a warning row `OVER TARGET: <n> s, target <t> s`
    /// with the slowest binaries, and the verdict stays as it is.
    #[arg(long, value_name = "SECONDS", required_if_eq("tier", "release"))]
    budget_secs: Option<u64>,
    /// The hard stop in seconds; by default twice `--budget-secs`. Each child's deadline is the
    /// time left before it. When it is reached the gate stops the running children, adds a failed
    /// `BUDGET` row that names the stage and exits 30.
    #[arg(long, value_name = "SECONDS", requires = "budget_secs")]
    ceiling_secs: Option<u64>,
    /// Run only the test binaries of one platform's tier: the binaries that the `<platform>`
    /// list of `gate-allowances.json` names. `windows`: the seams, store, daemon, CLI, working
    /// copy, io and release binaries. The report names every binary it left out.
    #[arg(long, value_enum, value_name = "PLATFORM")]
    platform_tier: Option<PlatformTier>,
    /// Run the failed test binaries of this report once more, one at a time, inside the time the
    /// first run left of `--budget-secs`. It refuses when more than three binaries failed, when
    /// a build stage failed or when any other row failed. The report keeps both results; after a
    /// good retry the run is `PASS (retried: <names>)`. Give it the run's `--tmp-root` and
    /// `--require-all`.
    #[arg(long, value_name = "REPORT", requires = "budget_secs", conflicts_with_all = ["focus", "only", "rebaseline"])]
    retry_failed: Option<PathBuf>,
    /// With `--retry-failed`: the open flake issue of each binary that may be retried, as comma-
    /// separated `<binary>=<issue id>` pairs (at most 64 pairs and 4096 bytes). Each retried
    /// row of the report takes the id of its binary, and the release counts a retried pass only
    /// when every retried binary has one. A link for a binary that was not retried is ignored.
    #[arg(long, value_name = "PAIRS", requires = "retry_failed")]
    flake_links: Option<String>,
}

/// The test tiers of `--tier`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum Tier {
    Release,
    Nightly,
}

/// Whether the perf tier stays out of this run: the release tier runs it only for `--only perf`.
fn release_skips_perf(tier: Option<Tier>, only: Option<&str>) -> bool {
    tier == Some(Tier::Release) && only != Some(report::PERF_AREA)
}

/// The platform tiers of `--platform-tier`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum PlatformTier {
    Windows,
}

impl PlatformTier {
    /// The tier's list name in `gate-allowances.json`.
    fn name(self) -> &'static str {
        match self {
            PlatformTier::Windows => "windows",
        }
    }
}

/// The checked `--tmp-root`, set once in `main`.
static TMP_ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();

/// `c` with its temporary files under the gate's `--tmp-root`, when there is one.
fn on_tmp_root(mut c: Command) -> Command {
    if let Some(Some(root)) = TMP_ROOT.get() {
        c.envs(rdy_qa::gate_steps::tmp_root_vars(root));
    }
    c
}

/// The file in `target/qa` that holds the test pool's wall-clock interval ([`pool_interval_json`]).
/// It is a diagnostic: nothing in the gate reads it.
const POOL_INTERVAL_FILE: &str = "pool-interval.json";

/// The seconds since the Unix epoch, now.
fn unix_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// The test pool's interval as one JSON object: its start and end in seconds since the Unix
/// epoch, how many binaries it ran and how many rdy-qa areas it ran at once.
fn pool_interval_json(start: f64, end: f64, binaries: usize, heavy_cap: usize) -> String {
    serde_json::json!({
        "start_unix": start,
        "end_unix": end,
        "secs": end - start,
        "binaries": binaries,
        "heavy_cap": heavy_cap,
    })
    .to_string()
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

/// The run's one clock, from the start of `main`.
static CLOCK: OnceLock<Clock> = OnceLock::new();
/// The stage that was running when the run's budget was spent.
static SPENT_IN: OnceLock<String> = OnceLock::new();
/// The gate's start, and every timed child so far, for the report's `## Timing` table.
static GATE_START: OnceLock<Instant> = OnceLock::new();
static RECORDS: Mutex<Vec<StageRecord>> = Mutex::new(Vec::new());
/// Each test binary the gate started, and its seconds.
static BINARY_TIMES: Mutex<Vec<(String, f64)>> = Mutex::new(Vec::new());

/// Runs a command with bounded output under `deadline`, keeping the exit status and the two
/// streams apart. Past the deadline the child is ended and its output names the stage.
fn step_out(name: &str, mut cmd: Command, deadline: Duration) -> ChildOutput {
    eprintln!("==> {name}");
    if let Some(out) = budget_spent(name) {
        return out;
    }
    cmd.current_dir(root());
    let t = Instant::now();
    let out = run_stage(name, cmd, deadline);
    record(name, t.elapsed().as_secs_f64(), out.ok);
    note_spent(name, &out);
    out
}

/// What a child of `stage` returns instead of starting, once the run's budget is spent.
fn budget_spent(stage: &str) -> Option<ChildOutput> {
    let clock = CLOCK.get()?;
    clock.spent().then(|| {
        SPENT_IN.get_or_init(|| stage.to_string());
        not_started(stage)
    })
}

/// Names `stage` as the one the budget was spent in, when its child ran out of the run's time.
fn note_spent(stage: &str, out: &ChildOutput) {
    if out.timed_out && CLOCK.get().is_some_and(Clock::spent) {
        SPENT_IN.get_or_init(|| stage.to_string());
    }
}

/// Adds one timed child to the report's `## Timing` table.
fn record(label: &str, secs: f64, ok: bool) {
    if let (Some(start), Ok(mut r)) = (GATE_START.get(), RECORDS.lock()) {
        r.push(StageRecord {
            label: label.into(),
            secs,
            ok,
            ended_at: start.elapsed().as_secs_f64(),
        });
    }
}

/// The deadline of the next child: the time left on the run's clock.
fn left() -> Duration {
    CLOCK.get().map_or(UNBOUNDED, Clock::left)
}

/// Runs a command, returning (success, stdout + stderr combined).
fn step(name: &str, cmd: Command, deadline: Duration) -> (bool, String) {
    let out = step_out(name, cmd, deadline);
    (out.ok, out.combined())
}

fn git(args: &[&str]) -> Option<String> {
    let o = Command::new("git")
        .args(args)
        .current_dir(root())
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The test threads of each heavy binary, from [`HEAVY_TEST_THREADS_VAR`]: `None` when it is
/// unset or empty.
fn heavy_threads_from_env() -> Result<Option<usize>, String> {
    let value = std::env::var(HEAVY_TEST_THREADS_VAR);
    match value {
        Err(std::env::VarError::NotUnicode(_)) => Err(format!(
            "{HEAVY_TEST_THREADS_VAR} is not text: it must be a whole number from 1 to 64, or unset"
        )),
        _ => heavy_test_threads(value.ok().as_deref()),
    }
}

/// The rdy-qa area that needs the release preflight.
const RELEASE_AREA: &str = "release";

/// What the gate does with one rdy-qa area binary of the plan once the pool has ended.
enum Pending {
    /// A step it needs failed: its skipped row.
    Skipped(Gate),
    /// Its binary was not built: a missing area.
    Missing,
    /// It ran.
    Run,
    /// The release area: its preflight decides ([`after_preflight`]).
    Preflight,
}

/// The release preflight of this run, timed in the log: it starts git and `rdy --version`.
fn release_preflight() -> Result<String, String> {
    eprintln!("==> release preflight beside the pool");
    let t = Instant::now();
    let revision = git(&["rev-parse", "--short", "HEAD"]);
    let git_secs = t.elapsed().as_secs_f64();
    let result = rdy_qa::release_preflight::run(&root(), revision);
    let secs = t.elapsed().as_secs_f64();
    eprintln!(
        "==> release preflight: {secs:.1} s (git {git_secs:.1} s, rdy --version and paths {:.1} s)",
        secs - git_secs
    );
    if let Err(e) = &result {
        eprintln!("release preflight refused: {e}");
    }
    result
}

/// The release preflight's row, and whether the release area runs: a passing row that names
/// the revision, or the refusal's failed row, and then the area is missing.
fn after_preflight(result: Result<String, String>) -> (Gate, bool) {
    match result {
        Ok(rev) => (
            Gate::ran("release preflight", true, format!("revision {rev}")),
            true,
        ),
        Err(e) => (Gate::ran("release preflight", false, e), false),
    }
}

/// Where the main thread's seconds went from the guarded listing's launch to the test pool's
/// start, in the order they ran: the listing's launch (its thread then runs beside the rest), the
/// area plan, the release preflight's seconds on the main thread (none now: it runs beside the
/// pool, so a run shows the area plan near zero), and the unit-test step and the jobs' order.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct PoolStart {
    /// Whether the guarded listing ran; without it the seconds count from the same point.
    listing: bool,
    launch: f64,
    areas: f64,
    /// The release preflight's seconds on the main thread, inside `areas`.
    preflight: f64,
    jobs: f64,
}

impl PoolStart {
    /// The log line that measures the wait before the pool.
    fn line(&self) -> String {
        let total = self.launch + self.areas + self.jobs;
        let from = if self.listing {
            "the guarded listing started"
        } else {
            "discovery"
        };
        format!(
            "==> pool start: {total:.1} s after {from} (listing launch {:.1} s, area plan {:.1} s \
             with release preflight {:.1} s, unit tests and job order {:.1} s)",
            self.launch, self.areas, self.preflight, self.jobs
        )
    }
}

/// The `rdy-qa` test directory: one test binary per area, `tests/<area>/main.rs`.
fn tests_dir() -> PathBuf {
    root().join("crates/rdy-qa/tests")
}

fn baseline_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("qa-baseline.json")
}

type Classes = BTreeMap<String, Baseline>;

/// An absent file is an empty map; a present but unreadable or unparseable file is an error
/// (and is never rewritten).
fn read_baselines() -> Result<Classes, String> {
    match std::fs::read_to_string(baseline_path()) {
        Ok(text) => report::parse_baselines(&text).map_err(|e| format!("qa-baseline.json: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Classes::new()),
        Err(e) => Err(format!("qa-baseline.json: {e}")),
    }
}

fn write_baselines(classes: &Classes) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(&serde_json::json!({ "classes": classes }))
        .expect("baseline json");
    std::fs::write(baseline_path(), text + "\n")
}

/// What the perf tier gives: the verdicts, the note and whether it passed.
type PerfResult = (Vec<perf::Verdict>, String, bool);

/// The exit code of a qa-perf run that has rows and a failure.
const PERF_ROWS_AND_FAILURE: i32 = 3;

/// `result` as it joins the gates. A failed perf run whose rows all pass, or that has none, adds
/// a failed `## Build gates` row with the note, so every failed run has a failing row.
fn join_perf(result: PerfResult, gates: &mut Vec<Gate>) -> PerfResult {
    let (verdicts, note, ok) = &result;
    if !ok && verdicts.iter().all(|v| v.pass) {
        gates.push(Gate::ran("perf (qa-perf)", false, note.clone()));
    }
    result
}

/// Runs the perf workload and compares it; returns (verdicts, note, ok).
fn perf_tier(rebaseline: bool, deep: bool, machine: &str, notes: &mut Vec<String>) -> PerfResult {
    let mut c = cargo(&["run", "-q", "-p", "rdy-qa", "--release", "--bin", "qa-perf"]);
    if deep {
        // the large tier (about 50k blocks, the `_50k` ops)
        c.env("RDY_QA_DEEP", "1");
    }
    let out = step_out("perf (qa-perf)", c, left());
    eprint!("{}", out.stderr);
    perf_result(
        &out,
        rebaseline,
        deep,
        machine,
        read_baselines,
        write_baselines,
        notes,
    )
}

/// What a finished qa-perf child gives. After exit 3 its rows are compared as usual and the run
/// still fails; after any other failure there are no rows. A failed run never writes the
/// baseline.
fn perf_result(
    out: &ChildOutput,
    rebaseline: bool,
    deep: bool,
    machine: &str,
    read: impl FnOnce() -> Result<Classes, String>,
    write: impl FnOnce(&Classes) -> std::io::Result<()>,
    notes: &mut Vec<String>,
) -> PerfResult {
    if out.ok {
        return compare_rows(&out.stdout, rebaseline, deep, machine, read, write, notes);
    }
    if out.timed_out {
        return (vec![], report::tail(&out.stderr, 1), false);
    }
    let mut why = format!("qa-perf exited with {}", out.status_text());
    let last = report::tail(&out.stderr, 1);
    if !last.is_empty() {
        why = format!("{why}: {last}");
    }
    if out.code != Some(PERF_ROWS_AND_FAILURE) {
        return (vec![], why, false);
    }
    if rebaseline {
        notes.push("The baseline was not rewritten: qa-perf failed.".into());
    }
    let (verdicts, note, _) = compare_rows(&out.stdout, false, deep, machine, read, write, notes);
    if verdicts.is_empty() {
        // why there is nothing to compare
        notes.push(note);
    }
    (verdicts, why, false)
}

/// Compares the measurements on the last line of qa-perf's stdout, or writes them as the baseline.
fn compare_rows(
    stdout: &str,
    rebaseline: bool,
    deep: bool,
    machine: &str,
    read: impl FnOnce() -> Result<Classes, String>,
    write: impl FnOnce(&Classes) -> std::io::Result<()>,
    notes: &mut Vec<String>,
) -> PerfResult {
    let measures: Vec<Measure> = match stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
    {
        Some(Ok(m)) => m,
        _ => return (vec![], "qa-perf printed no measurements".into(), false),
    };

    if measures.is_empty() {
        return (vec![], "qa-perf measured nothing".into(), false);
    }
    let mut classes = match read() {
        Ok(c) => c,
        Err(e) => {
            return (
                vec![],
                format!("Baseline unusable, left untouched: {e}"),
                false,
            );
        }
    };
    let missing = !classes.contains_key(machine);
    let verdicts;
    let note;
    let decision = perf::tier_decision(missing, rebaseline);
    if decision == perf::TierDecision::NotCompared {
        // nothing is written: a machine class needs two runs within 10%, then --rebaseline
        verdicts = perf::not_compared(&measures);
        note = perf::not_compared_note(machine);
    } else if decision.writes_baseline() {
        verdicts = perf::compare(None, &measures, perf::Mode::Record);
        // the measured ops replace their entries and every other op is kept, so a typical-tier
        // rebaseline never deletes the `_50k` baseline
        let merged = perf::merge_baseline(classes.get(machine), machine, &measures);
        classes.insert(machine.to_string(), merged);
        if let Err(e) = write(&classes) {
            return (
                verdicts,
                format!("could not write the baseline: {e}"),
                false,
            );
        }
        note =
            format!("Rebaselined `{machine}` in crates/rdy-qa/qa-baseline.json (commit the diff).");
    } else {
        // a typical run does not measure the `_50k` ops: their absence is not drift
        let base = classes.get(machine).map(|b| {
            if deep {
                b.clone()
            } else {
                perf::typical_only(b)
            }
        });
        if let Some(b) = &base {
            notes.extend(report::baseline_drift(b, &measures));
        }
        verdicts = perf::compare(base.as_ref(), &measures, perf::Mode::Compare);
        note = format!("Compared against the baseline for `{machine}`.");
    }
    let ok = verdicts.iter().all(|v| v.pass);
    (verdicts, note, ok)
}

/// The deadline of the `--list` of a binary that was stopped at its deadline ([`Launch::hung_row`]).
const HUNG_LISTING_DEADLINE: Duration = Duration::from_secs(120);

/// The test binaries of one run, by key, and the environment Cargo gives each one.
struct Launch<'a> {
    args: &'a Args,
    envs: &'a BTreeMap<PathBuf, AreaEnv>,
    tmp_root: Option<&'a Path>,
    /// The test threads of each heavy binary ([`gate_steps::HEAVY_TEST_THREADS_VAR`]); `None`
    /// starts them as before.
    heavy_threads: Option<usize>,
    /// The deadline of each binary in a run with no budget: [`UNBUDGETED_BINARY_DEADLINE`],
    /// which only a test shortens.
    unbudgeted: Duration,
}

/// The deadline of one test binary, from the time `left` on the run's clock: that time, and
/// `unbudgeted` when the clock has no ceiling.
fn binary_deadline(left: Duration, unbudgeted: Duration) -> Duration {
    if left == UNBOUNDED { unbudgeted } else { left }
}

impl Launch<'_> {
    /// The failed row of the binary `bin` that ran for the report row `label`, when the fixed
    /// deadline of a run with no budget ended it: the timeout, the tests of the binary's `--list`
    /// with no result in its output (those libtest reported as slow first), and the last 20 lines
    /// of that output. A row, and only a row, starts the listing, under [`HUNG_LISTING_DEADLINE`];
    /// a failed listing is one line in the row. A run with a budget has no row, because its
    /// `BUDGET` row names the stage.
    fn hung_row(&self, label: &str, bin: Option<&TestBinary>, out: &ChildOutput) -> Option<Gate> {
        if !out.timed_out || left() != UNBOUNDED {
            return None;
        }
        // the gate's own deadline line is not the binary's output
        let line = deadline_line(label, self.unbudgeted);
        let stderr = out.stderr.trim_end();
        let stderr = stderr.strip_suffix(&line).unwrap_or(stderr);
        let mut detail = format!("timed out after {} s", self.unbudgeted.as_secs());
        let captured = format!("{}{stderr}", out.stdout);
        if let Some(bin) = bin {
            let list = run_stage(
                &format!("list the tests of {label}"),
                rdy_qa::gate_steps::list_command(&bin.path, &root()),
                HUNG_LISTING_DEADLINE,
            );
            if !list.ok {
                detail = format!(
                    "{detail}\nthe tests of this binary could not be listed: {}",
                    list.status_text()
                );
            } else {
                let mut unfinished = report::unfinished_tests(&list.stdout, &captured);
                // the sort is stable: list order stays within each group
                unfinished.tests.sort_by_key(|(_, slow)| !slow);
                if !unfinished.tests.is_empty() {
                    detail = format!(
                        "{detail}\n{} of {} listed tests have no result:",
                        unfinished.tests.len(),
                        unfinished.listed
                    );
                    for (name, slow) in &unfinished.tests {
                        let mark = if *slow {
                            " (running for over 60 seconds)"
                        } else {
                            ""
                        };
                        detail = format!("{detail}\n{name}{mark}");
                    }
                } else if unfinished.listed > 0 {
                    detail = format!("{detail}\nevery listed test has a result");
                }
            }
        }
        let tail = report::tail(&captured, 20);
        if !tail.is_empty() {
            detail = format!("{detail}\n{tail}");
        }
        Some(Gate::ran(label, false, detail))
    }

    /// Runs the test binary `bin` directly, as `cargo test` would, for the report row `label`:
    /// Cargo's environment for it with an empty person home of its own ([`isolate_area_person`]),
    /// `RDY_QA_REQUIRE_ALL` and `RDY_QA_DEEP` when the gate runs with them, and the temp root
    /// unless the binary is a real-disk binary. Its deadline is [`binary_deadline`].
    fn run(&self, bin: &TestBinary, label: &str) -> (ChildOutput, Duration) {
        let Some(env) = self.envs.get(&canonical(&bin.path)) else {
            let out = ChildOutput {
                stderr: format!(
                    "Cargo gave no environment for {} ({})",
                    bin.key(),
                    bin.path.display()
                ),
                ..ChildOutput::default()
            };
            return (out, Duration::ZERO);
        };
        let mut env = env.clone();
        // short, for the sockets of a meta project below it; removed when the binary has ended
        let home = rdy_qa::daemon::short_tempdir();
        isolate_area_person(&mut env, home.path());
        if self.args.require_all {
            env.vars
                .insert(rdy_qa::skip::REQUIRE_ALL.to_string(), "1".to_string());
        }
        if self.args.deep {
            env.vars.insert("RDY_QA_DEEP".to_string(), "1".to_string());
        }
        if let Some(root) = self.tmp_root
            && !on_real_disk(&bin.package, &bin.name)
        {
            for (k, v) in rdy_qa::gate_steps::tmp_root_vars(root) {
                env.vars.insert(k.into(), v.to_string_lossy().into_owned());
            }
        }
        if let Some(out) = budget_spent(label) {
            return (out, Duration::ZERO);
        }
        let deadline = binary_deadline(left(), self.unbudgeted);
        let test_args = area_test_args(&bin.package, &bin.kind, &bin.name, self.heavy_threads);
        let test_args: Vec<&str> = test_args.iter().map(String::as_str).collect();
        let run = launch_area(&bin.path, &env, &test_args, label, deadline);
        record(label, run.elapsed.as_secs_f64(), run.out.ok);
        note_spent(label, &run.out);
        if let Ok(mut t) = BINARY_TIMES.lock() {
            t.push((bin.key(), run.elapsed.as_secs_f64()));
        }
        (run.out, run.elapsed)
    }
}

/// The allowances of this platform's test binaries, read once in `main`.
static ALLOWANCES: OnceLock<Allowances> = OnceLock::new();

/// The path of the allowances file.
fn allowances_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("gate-allowances.json")
}

/// Each test binary the gate started and its seconds, slowest first.
fn binary_times() -> Vec<(String, f64)> {
    let mut t = BINARY_TIMES.lock().map(|t| t.clone()).unwrap_or_default();
    t.sort_by(|a, b| b.1.total_cmp(&a.1));
    t
}

/// `path`, canonical when it can be.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The flake issue links of `--flake-links`, by binary: none without the flag.
fn retry_links(args: &Args) -> Result<BTreeMap<String, String>, String> {
    rdy_qa::retry::flake_links(args.flake_links.as_deref().unwrap_or(""))
}

/// `--retry-failed`: runs the failed test binaries of the first run's report once more, one at
/// a time, on the clock's time left, and writes the report with both results: the first run's
/// files are kept beside it as `report.first.json` and `report.first.md`. Returns the exit code.
fn retry(
    args: &Args,
    path: &Path,
    first: &serde_json::Value,
    tmp_root: Option<&Path>,
    tier_keys: Option<&BTreeSet<String>>,
) -> i32 {
    use rdy_qa::retry::{Retried, apply, apply_failures, markdown_with_failures, targets};
    let spent = || CLOCK.get().is_some_and(Clock::spent);
    let links = match retry_links(args) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let targets = match targets(first) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("--retry-failed: {e}");
            return 2;
        }
    };
    eprintln!("==> retry: {}", targets.join(", "));
    let mut stages = Stages::new(false);
    let (gates, out) = build_steps(&mut stages, tier_keys, |l, c, _| step(l, c, left()));
    if let Some(g) = gates.iter().find(|g| !g.pass) {
        eprintln!("--retry-failed: {} failed: {}", g.name, g.detail);
        return gate_exit(false, spent());
    }
    let binaries = parse_test_binaries(&out);
    let envs: BTreeMap<PathBuf, AreaEnv> =
        match probe_envs(tier_keys, |c| step_out("env probe", c, left())) {
            Ok(found) => found
                .into_iter()
                .map(|(exe, env)| (canonical(&exe), env))
                .collect(),
            Err(e) => {
                eprintln!("--retry-failed: {e}");
                return gate_exit(false, spent());
            }
        };
    // main has checked the variable; a retry takes the same value
    let heavy_threads = heavy_threads_from_env().ok().flatten();
    let launch = Launch {
        args,
        envs: &envs,
        tmp_root,
        heavy_threads,
        unbudgeted: UNBUDGETED_BINARY_DEADLINE,
    };
    let mut rows: Vec<Retried> = vec![];
    let mut failures = vec![];
    for key in &targets {
        let row = match binaries.iter().find(|b| &b.key() == key) {
            Some(b) => {
                let (out, elapsed) = launch.run(b, &format!("retry {key}"));
                let run = report::parse_cargo_test(&out.combined());
                if !out.ok {
                    eprintln!("{}", report::tail(&out.combined(), 40));
                }
                let ok = out.ok && run.failed == 0;
                if !ok {
                    failures.extend(report::binary_failures(key, &run, &out.stderr));
                }
                Retried {
                    binary: key.clone(),
                    ok,
                    exit: out.status_text(),
                    passed: run.passed,
                    failed: run.failed,
                    secs: elapsed.as_secs_f64(),
                    flake_issue: links.get(key).cloned(),
                }
            }
            None => Retried {
                binary: key.clone(),
                ok: false,
                exit: "not built".into(),
                passed: 0,
                failed: 0,
                secs: 0.0,
                flake_issue: links.get(key).cloned(),
            },
        };
        eprintln!(
            "==> retry {key}: {} ({:.1} s)",
            if row.ok { "PASS" } else { "FAIL" },
            row.secs
        );
        rows.push(row);
    }
    let mut rep = first.clone();
    let pass = apply(&mut rep, &rows);
    apply_failures(&mut rep, &failures);
    let dir = path.parent().unwrap_or(Path::new("."));
    let md = dir.join("report.md");
    let first_md = std::fs::read_to_string(&md).unwrap_or_default();
    let written = std::fs::copy(path, dir.join("report.first.json"))
        .and_then(|_| std::fs::write(dir.join("report.first.md"), &first_md))
        .and_then(|_| {
            std::fs::write(
                path,
                serde_json::to_string_pretty(&rep).expect("report serializes"),
            )
        })
        .and_then(|_| {
            std::fs::write(
                &md,
                markdown_with_failures(&first_md, &rows, &failures, pass),
            )
        });
    if let Err(e) = written {
        eprintln!("--retry-failed: could not write the report: {e}");
        return 2;
    }
    println!("{}", md.display());
    println!("{}", rdy_qa::retry::verdict(pass, &rows));
    gate_exit(pass, spent())
}

/// Each test binary's count of nightly-tier tests (`mod nightly`), from its `--list`, by key;
/// and one line for each listing that failed.
fn nightly_counts(binaries: &[TestBinary]) -> (BTreeMap<String, usize>, Vec<String>) {
    let outs = run_areas(
        binaries,
        |_| false,
        BINARY_JOBS,
        |b| {
            budget_spent("list nightly tests").unwrap_or_else(|| {
                run_stage(
                    "list nightly tests",
                    rdy_qa::gate_steps::list_command(&b.path, &root()),
                    left(),
                )
            })
        },
    );
    let mut counts = BTreeMap::new();
    let mut problems = vec![];
    for (b, out) in binaries.iter().zip(outs) {
        if out.ok {
            counts.insert(b.key(), rdy_qa::gate_steps::nightly_count(&out.stdout));
        } else {
            problems.push(format!(
                "nightly listing of {} failed: {}",
                b.key(),
                out.status_text()
            ));
        }
    }
    (counts, problems)
}

fn main() {
    // one clock for the whole run, the builds included: under `cargo qa` it starts with the
    // Cargo that built this gate
    let now = Instant::now();
    let start = rdy_qa::gate_steps::process_elapsed()
        .and_then(|e| now.checked_sub(e))
        .unwrap_or(now);
    let args = Args::parse();
    let heavy_threads = heavy_threads_from_env().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2);
    });
    // a retry has the time that the first run left of the budget
    let first = args.retry_failed.as_deref().map(|path| {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("--retry-failed {}: {e}", path.display()))
            .and_then(|t| {
                serde_json::from_str::<serde_json::Value>(&t)
                    .map_err(|e| format!("--retry-failed {}: {e}", path.display()))
            });
        text.unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(2);
        })
    });
    let ceiling = args
        .ceiling_secs
        .or_else(|| args.budget_secs.map(|b| b * u64::from(CEILING_FACTOR)));
    let (target, ceiling) = match &first {
        Some(report) => (
            args.budget_secs
                .map(|b| rdy_qa::retry::time_left(b, report)),
            ceiling.map(|c| rdy_qa::retry::time_left(c, report)),
        ),
        None => (args.budget_secs, ceiling),
    };
    let clock = *CLOCK.get_or_init(|| {
        Clock::started(
            start,
            target.map(Duration::from_secs),
            ceiling.map(Duration::from_secs),
        )
    });
    if args.tier == Some(Tier::Nightly) {
        rdy_qa::gate_steps::set_nightly_tier();
    }
    if cfg!(windows)
        && let Err(e) = rdy_qa::gate_steps::step_aside()
    {
        eprintln!("could not move the running gate aside: {e}");
        std::process::exit(2);
    }
    if let Some(f) = &args.focus {
        let mut env = vec![];
        if args.require_all {
            env.push((rdy_qa::skip::REQUIRE_ALL, "1"));
        }
        if args.deep {
            env.push(("RDY_QA_DEEP", "1"));
        }
        std::process::exit(rdy_qa::focus::main(f, &root(), &env, run_bounded));
    }
    // the gate builds in the gate profile and finds its probe runner beside itself
    let own = std::env::current_exe()
        .ok()
        .and_then(|e| rdy_qa::gate_steps::profile_dir_of(&e));
    if own.as_deref() != Some(rdy_qa::gate_steps::GATE_PROFILE) {
        eprintln!(
            "qa-gate runs in the gate profile, not {}: start it with `cargo qa`",
            own.as_deref().unwrap_or("an unknown profile")
        );
        std::process::exit(2);
    }
    let tmp_root = match args
        .tmp_root
        .as_deref()
        .map(rdy_qa::gate_steps::check_tmp_root)
    {
        Some(Err(e)) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
        Some(Ok(dir)) => Some(dir),
        None => None,
    };
    TMP_ROOT.get_or_init(|| tmp_root.clone());
    let allowances = std::fs::read_to_string(allowances_path())
        .map_err(|e| format!("gate-allowances.json: {e}"))
        .and_then(|t| Allowances::parse(&t));
    let allowance_error = allowances.as_ref().err().cloned();
    ALLOWANCES.get_or_init(|| allowances.unwrap_or_default());
    GATE_START.get_or_init(|| start);
    let tier_keys: Option<BTreeSet<String>> = match args.platform_tier {
        None => None,
        Some(p) => match ALLOWANCES.get().map(|a| a.platform_tier(p.name())) {
            Some(Ok(keys)) => Some(keys),
            Some(Err(e)) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
            None => None,
        },
    };
    if let (Some(path), Some(report)) = (&args.retry_failed, &first) {
        std::process::exit(retry(
            &args,
            path,
            report,
            tmp_root.as_deref(),
            tier_keys.as_ref(),
        ));
    }
    if now > start {
        record("qa-gate build", (now - start).as_secs_f64(), true);
    }
    // A crashed run must not leave a stale verdict, or a stale pool interval, behind.
    for f in ["report.md", "report.json", POOL_INTERVAL_FILE] {
        let _ = std::fs::remove_file(root().join("target/qa").join(f));
    }
    let mut notes: Vec<String> = vec![];
    // The release tier leaves the perf tier to the nightly run, unless `--only perf` asks for it.
    let release_skips_perf = release_skips_perf(args.tier, args.only.as_deref());
    let mut plan = match report::plan(
        args.only.as_deref(),
        &report::test_areas(&tests_dir()),
        args.skip_perf || release_skips_perf,
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    // A platform tier runs only the rdy-qa areas its list names; the nightly run runs the rest.
    let (tier_files, mut outside_tier) =
        Allowances::split_tier_areas(&plan.files, tier_keys.as_ref());
    plan.files = tier_files;

    let machine = perf::machine_class();
    // a failed step skips the steps that need it, unless --all-stages
    let mut stages = Stages::new(args.all_stages);
    // Lints and the Python CI tests do not depend on the machine (apart from `cfg(windows)`
    // code, which a Windows run lints), so the release tier runs them on Linux only.
    let lint_here = args.tier != Some(Tier::Release) || std::env::consts::OS == "linux";
    let lint = plan.checks && lint_here;
    // the stages after the prerequisites, and what each needs
    let stage_plan = StagePlan::new();
    // The Python CI tests and fmt need no build, so they run beside it, each in its own thread, in
    // the default fast gate and `--only <area>` (the plan's checks), never in `--focus` or `--only
    // perf`. Clippy runs beside the test pool. The gate waits for them before its fresh check.
    let mut lints = if lint {
        Lints::beside_build(
            std::env::consts::OS,
            |l: &str, c, _| step(l, on_tmp_root(c), left()),
            |l: &str, c, _| step(l, c, left()),
        )
    } else {
        Lints::default()
    };
    let mut gates: Vec<Gate> = vec![];
    if let Some(e) = allowance_error {
        gates.push(Gate::ran("gate allowances", false, e));
    }
    // the one build: the `rdy` binary, every crate's tests and every rdy-qa binary, in the
    // gate profile; a platform tier builds only the test targets it runs
    let (prerequisites, build_out) = build_steps(&mut stages, tier_keys.as_ref(), |l, c, _| {
        step(l, c, left())
    });
    gates.extend(prerequisites);
    let build_ok = !gates.iter().any(|g| g.name == BUILD_STEP && !g.pass);
    let binaries = if build_ok {
        parse_test_binaries(&build_out)
    } else {
        vec![]
    };
    let mut areas: Vec<Area> = vec![];
    let mut seeds = vec![];

    let StagePlan {
        env: env_step,
        workspace,
        discovery,
        lib,
        perf: perf_step,
        ..
    } = stage_plan.clone();
    let area_step = |binary: &str| stage_plan.area(binary);

    if plan.checks && !lint_here {
        notes.push(format!(
            "fmt, clippy and the Python CI tests: not run on {} in the release tier; the Linux job runs them",
            std::env::consts::OS
        ));
    }

    // Cargo's own environment for each test binary: Cargo runs every test target once through
    // the probe runner, which records it.
    let mut envs: BTreeMap<PathBuf, AreaEnv> = BTreeMap::new();
    let needs_env = plan.checks || plan.lib || !plan.files.is_empty();
    if needs_env {
        match stages.blocked(&env_step) {
            Some(root) => gates.push(stages.skip(&env_step, root)),
            None => {
                let probed = probe_envs(tier_keys.as_ref(), |c| step_out("env probe", c, left()));
                let ok = probed.is_ok();
                match probed {
                    Ok(found) => {
                        envs = found
                            .into_iter()
                            .map(|(exe, env)| (canonical(&exe), env))
                            .collect();
                        gates.push(Gate::ran(&env_step.id, true, String::new()));
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        gates.push(Gate::ran(&env_step.id, false, e));
                    }
                }
                stages.record(&env_step, ok);
            }
        }
    }
    // Clippy needs no build and no test step needs it: it runs beside the test pool. It starts
    // after the env probe, so the two Cargo builds do not overlap.
    if lint {
        lints.start_clippy(&stage_plan, &mut stages, |l: &str, c, _| step(l, c, left()));
    }
    let launch = Launch {
        args: &args,
        envs: &envs,
        tmp_root: tmp_root.as_deref(),
        heavy_threads,
        unbudgeted: UNBUDGETED_BINARY_DEADLINE,
    };
    // A platform tier runs only the binaries its list names; the nightly run runs the rest.
    let in_tier = |key: &str| tier_keys.as_ref().is_none_or(|k| k.contains(key));

    // the workspace's test binaries, every crate's but rdy-qa's
    let mut ws_bins: Vec<&TestBinary> = vec![];
    let mut ws_ran = false;
    if plan.checks {
        match stages.blocked(&workspace) {
            Some(root) => gates.push(stages.skip(&workspace, root)),
            None => {
                ws_ran = true;
                for b in binaries.iter().filter(|b| b.package != "rdy-qa") {
                    if in_tier(&b.key()) {
                        ws_bins.push(b);
                    } else {
                        outside_tier.push(b.key());
                    }
                }
                // and the ones the tier's build does not make
                if let (Some(keys), Some(a)) = (&tier_keys, ALLOWANCES.get()) {
                    outside_tier.extend(a.workspace_outside_tier(keys));
                }
            }
        }
    }

    let mut gate = |name: &str, ok: bool, detail: String| {
        gates.push(Gate::ran(name, ok, detail));
    };

    // A test file without its `mod` line in its area's `main.rs` compiles and never runs.
    if plan.checks || !plan.files.is_empty() {
        let problems = report::layout_problems(&tests_dir());
        gate(
            "rdy-qa test layout",
            problems.is_empty(),
            problems.join("\n"),
        );
        // Unix-only code lives only in the seam modules (FW-XP1 D-1RXEA).
        let problems = rdy_qa::seams::seam_problems(&root());
        gate("unix seams", problems.is_empty(), problems.join("\n"));
        // rdy's own ids stay in comments, never in text for people or agents.
        let problems = rdy_qa::user_ids::user_id_problems(&root());
        gate("user-facing ids", problems.is_empty(), problems.join("\n"));
    }

    // Cargo's artifact record of the build names every test executable. A binary it does not
    // name is missing, and its area fails.
    let qa_exes: Vec<&TestBinary> = binaries
        .iter()
        .filter(|b| b.package == "rdy-qa" && b.kind == "test")
        .collect();
    let mut discovery_ok = true;
    let mut discovery_ran = false;
    if plan.guarded || !plan.files.is_empty() {
        if let Some(root) = stages.blocked(&discovery) {
            discovery_ok = false;
            gates.push(stages.skip(&discovery, root));
        } else {
            discovery_ran = true;
            let names: Vec<String> = qa_exes.iter().map(|e| e.name.clone()).collect();
            let problems = report::missing_binaries(&plan.files, &names);
            discovery_ok = problems.is_empty();
            gates.push(Gate::ran(&discovery.id, discovery_ok, problems.join("\n")));
            stages.record(&discovery, discovery_ok);
        }
    }

    // Each executable lists its own tests, run directly (no shell); its stdout is the listing.
    // The listings run BINARY_JOBS at a time (gate_steps::list_guarded). The listing runs beside
    // the test pool, because it needs only the built binaries. The main thread's seconds from
    // here to the pool's start go to the log ([`PoolStart`]).
    let listing_start = Instant::now();
    let guarded_listing = (plan.guarded && discovery_ran).then(|| {
        eprintln!("==> list guarded tests");
        let exes: Vec<TestExe> = qa_exes
            .iter()
            .map(|b| TestExe {
                name: b.name.clone(),
                path: b.path.clone(),
            })
            .collect();
        start_guarded_listing(exes, root().join("crates/rdy-qa"), |c| {
            budget_spent("list guarded tests")
                .unwrap_or_else(|| run_stage("list guarded tests", c, left()))
        })
    });
    let mut pool_start = PoolStart {
        listing: guarded_listing.is_some(),
        launch: listing_start.elapsed().as_secs_f64(),
        ..PoolStart::default()
    };
    let areas_start = Instant::now();

    // The hardening suite; each area reports as one row (an area of two binaries, `engine` and
    // `engine_read`, sums them, and each binary keeps its own evidence row). After a failed
    // discovery each binary is a skipped row instead, unless --all-stages. The rows and areas
    // keep the plan's order however the binaries ran.
    let mut pending = Vec::with_capacity(plan.files.len());
    let mut to_run: Vec<String> = vec![];
    for binary in &plan.files {
        let step_def = area_step(binary);
        if let Some(root) = stages.blocked(&step_def) {
            pending.push(Pending::Skipped(stages.skip(&step_def, root)));
            continue;
        }
        if !qa_exes.iter().any(|e| &e.name == binary) {
            pending.push(Pending::Missing);
            continue;
        }
        to_run.push(binary.clone());
        // the release area's preflight runs beside the pool; the area waits for it
        pending.push(if binary == RELEASE_AREA {
            Pending::Preflight
        } else {
            Pending::Run
        });
    }
    pool_start.areas = areas_start.elapsed().as_secs_f64();
    let jobs_start = Instant::now();

    // the rdy-qa unit tests
    let mut lib_ran = false;
    let lib_bin = binaries
        .iter()
        .find(|b| b.package == "rdy-qa" && b.kind == "lib");
    if plan.lib {
        if let Some(root) = stages.blocked(&lib) {
            gates.push(stages.skip(&lib, root));
        } else if lib_bin.is_none_or(|b| in_tier(&b.key())) {
            lib_ran = true;
        } else {
            outside_tier.push("rdy-qa/lib/rdy_qa".into());
        }
    }

    // Every test binary of the run shares one pool: the workspace's, the rdy-qa areas' and the
    // rdy-qa unit tests. The largest allowances start first, so the last one to start is a short
    // one; with none, the real-disk binaries, which are slow. A binary in SERIAL_AREAS runs alone
    // after the pool. The results come back in the order of the jobs.
    enum Job<'a> {
        Workspace(&'a TestBinary),
        Area(&'a str),
        Lib,
    }
    let job_key = |j: &Job| match j {
        Job::Workspace(b) => b.key(),
        Job::Area(a) => format!("rdy-qa/test/{a}"),
        Job::Lib => "rdy-qa/lib/rdy_qa".into(),
    };
    let mut jobs: Vec<Job> = ws_bins.iter().map(|b| Job::Workspace(b)).collect();
    jobs.extend(to_run.iter().map(|a| Job::Area(a)));
    if lib_ran {
        jobs.push(Job::Lib);
    }
    let jobs: Vec<Job> = {
        let keys: Vec<String> = jobs.iter().map(job_key).collect();
        let allowances = ALLOWANCES.get().cloned().unwrap_or_default();
        let mut slots: Vec<Option<Job>> = jobs.into_iter().map(Some).collect();
        pool_order(&keys, std::env::consts::OS, &allowances)
            .into_iter()
            .filter_map(|i| slots[i].take())
            .collect()
    };
    let alone = |j: &Job| matches!(j, Job::Area(a) if SERIAL_AREAS.contains(a));
    let heavy_cap = heavy_jobs(tmp_root.is_some());
    pool_start.jobs = jobs_start.elapsed().as_secs_f64();
    let t = Instant::now();
    let pool_began = unix_secs();
    if !jobs.is_empty() {
        eprintln!("{}", pool_start.line());
        eprintln!(
            "==> test pool: {} binaries, {BINARY_JOBS} at a time, {heavy_cap} of them rdy-qa areas",
            jobs.len()
        );
    }
    let heavy = |j: &Job| match j {
        Job::Workspace(b) => is_heavy(&b.package, &b.kind, &b.name),
        Job::Area(a) => is_heavy("rdy-qa", "test", a),
        Job::Lib => false,
    };
    // the name of a job's run, in the log and in the row of a binary that hung
    let label = |j: &Job| match j {
        Job::Workspace(b) => format!("workspace {}", b.key()),
        Job::Area(a) => area_step(a).id,
        Job::Lib => lib.id.clone(),
    };
    // The release preflight starts `rdy --version` and git. It runs on its own thread beside the
    // pool: only the release area waits for it, and runs only when it passed.
    let needs_preflight = |j: &Job| matches!(j, Job::Area(a) if *a == RELEASE_AREA);
    let preflight = jobs.iter().any(needs_preflight).then(|| PoolCheck {
        needs: &needs_preflight,
        check: Box::new(release_preflight),
    });
    let (ran, mut preflight) = run_areas_checked(
        &jobs,
        alone,
        BINARY_JOBS,
        heavy,
        heavy_cap,
        preflight,
        |j| match j {
            Job::Workspace(b) => launch.run(b, &label(j)).0,
            Job::Area(binary) => {
                let id = label(j);
                let exe = qa_exes
                    .iter()
                    .find(|e| e.name == *binary)
                    .expect("only found binaries run");
                eprintln!("==> {id}");
                let (out, elapsed) = launch.run(exe, &id);
                eprintln!("==> {id}: {:.1} s", elapsed.as_secs_f64());
                out
            }
            Job::Lib => {
                eprintln!("==> {}", lib.id);
                match lib_bin {
                    Some(exe) => launch.run(exe, &lib.id).0,
                    None => ChildOutput {
                        stderr: "the build named no rdy-qa unit-test executable".into(),
                        ..ChildOutput::default()
                    },
                }
            }
        },
    );
    let pool_secs = t.elapsed().as_secs_f64();
    if !jobs.is_empty() {
        // the pool's wall-clock interval, for a resource sampler beside the gate (gate.yml)
        let line = pool_interval_json(pool_began, unix_secs(), jobs.len(), heavy_cap);
        eprintln!("==> test pool interval: {line}");
        let dir = root().join("target/qa");
        if let Err(e) = std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(dir.join(POOL_INTERVAL_FILE), format!("{line}\n")))
        {
            eprintln!("==> test pool interval: not written: {e}");
        }
    }
    // a refused preflight's release area did not run: it is in neither the pool nor its results
    let ran: Vec<(&Job, ChildOutput)> = jobs
        .iter()
        .zip(ran)
        .filter_map(|(j, out)| out.map(|out| (j, out)))
        .collect();
    let jobs_empty = ran.is_empty();
    if !jobs_empty {
        record("test pool", pool_secs, ran.iter().all(|(_, o)| o.ok));
    }
    let mut failed_binaries: Vec<String> = vec![];
    let mut ws_out: Vec<(&TestBinary, ChildOutput)> = vec![];
    let mut area_out: BTreeMap<String, ChildOutput> = BTreeMap::new();
    let mut lib_out: Option<ChildOutput> = None;
    let mut hung: Vec<Gate> = vec![];
    for (j, out) in ran {
        if !out.ok {
            failed_binaries.push(job_key(j));
        }
        let bin = match j {
            Job::Workspace(b) => Some(*b),
            Job::Area(a) => qa_exes.iter().copied().find(|e| e.name == *a),
            Job::Lib => lib_bin,
        };
        hung.extend(launch.hung_row(&label(j), bin, &out));
        match j {
            Job::Workspace(b) => ws_out.push((b, out)),
            Job::Area(a) => {
                area_out.insert(a.to_string(), out);
            }
            Job::Lib => lib_out = Some(out),
        }
    }
    failed_binaries.sort();
    if !outside_tier.is_empty() {
        outside_tier.sort();
        outside_tier.dedup();
        notes.push(format!(
            "{} test binaries are outside the {} tier and did not run (the nightly run runs them): {}",
            outside_tier.len(),
            args.platform_tier.map_or("platform", PlatformTier::name),
            outside_tier.join(", ")
        ));
    }

    if ws_ran {
        // the report rows keep the binaries' key order
        ws_out.sort_by_key(|a| a.0.key());
        let mut text = String::new();
        let mut failed = vec![];
        let mut failures = vec![];
        for (b, out) in &ws_out {
            text.push_str(&out.combined());
            if !out.ok {
                failed.push(format!("{} ({})", b.key(), out.status_text()));
                let run = report::parse_cargo_test(&out.combined());
                failures.extend(report::binary_failures(&b.key(), &run, &out.stderr));
            }
            if out.timed_out {
                notes.push(report::tail(&out.stderr, 1));
            }
        }
        let ok = failed.is_empty() && !ws_out.is_empty();
        let run = report::parse_cargo_test(&text);
        seeds.extend(report::failing_seeds(&text));
        let mut detail = report::workspace_test_detail(ok, &run, &text);
        if !failed.is_empty() {
            detail += &format!("\nfailed binaries: {}", failed.join(", "));
        }
        let empty = report::ran_nothing(&run);
        stages.record(&workspace, ok && !empty);
        let mut gate = Gate::ran(&workspace.id, ok && !empty, detail);
        gate.failures = failures;
        gates.push(gate);
    }

    for (binary, item) in plan.files.iter().zip(pending) {
        let out = match item {
            Pending::Skipped(g) => {
                gates.push(g);
                continue;
            }
            Pending::Missing => {
                report::add_missing(&mut areas, binary);
                continue;
            }
            Pending::Run => area_out.remove(binary).expect("one output per run"),
            Pending::Preflight => {
                let result = preflight.take().expect("the release area's preflight ran");
                match after_preflight(result) {
                    (row, true) => {
                        gates.push(row);
                        area_out.remove(binary).expect("one output per run")
                    }
                    (row, false) => {
                        gates.push(row);
                        report::add_missing(&mut areas, binary);
                        continue;
                    }
                }
            }
        };
        let text = out.combined();
        let run = report::parse_cargo_test(&text);
        seeds.extend(report::failing_seeds(&text));
        if !out.ok && run.failures.is_empty() {
            eprintln!("{text}");
        }
        if out.dropped > 0 {
            notes.push(format!(
                "`{binary}` output cut: {} bytes dropped from the front",
                out.dropped
            ));
        }
        if out.timed_out {
            notes.push(report::tail(&out.stderr, 1));
        }
        report::add_run_with_exit(&mut areas, binary, out.ok, &out.status_text(), run);
    }
    if !discovery_ok && (discovery_ran || args.all_stages) {
        // a binary that Cargo did not name has no run above; name it in its area
        for binary in &plan.files {
            if !areas
                .iter()
                .any(|a| a.binaries.iter().any(|b| &b.name == binary))
                && !gates.iter().any(|g| g.name == area_step(binary).id)
            {
                report::add_missing(&mut areas, binary);
            }
        }
    }

    gates.extend(hung);

    if let Some(out) = lib_out {
        let text = out.combined();
        let run = report::parse_cargo_test(&text);
        seeds.extend(report::failing_seeds(&text));
        if !out.ok && run.failures.is_empty() {
            eprintln!("{text}");
        }
        if out.timed_out {
            notes.push(report::tail(&out.stderr, 1));
        }
        report::add_run_with_exit(&mut areas, "lib", out.ok, &out.status_text(), run);
    }

    // The lint steps end before the fresh check and the report. The Python CI tests keep their
    // first row and report line.
    let (lint_rows, lint_notes) = lints.finish(&stage_plan, &mut stages);
    for row in lint_rows {
        if row.name == PYTHON_CI_GATE {
            gates.insert(0, row);
        } else {
            gates.push(row);
        }
    }
    for (i, line) in lint_notes.into_iter().enumerate() {
        notes.insert(i, line);
    }

    // The tests must not have changed the build: a second build of the same command is fresh.
    if build_ok && (plan.checks || !plan.files.is_empty()) {
        let out = step_out("fresh check", discover_command(tier_keys.as_ref()), left());
        let stale = if out.ok {
            stale_units(&out.stdout)
        } else {
            vec![format!("the build exited with {}", out.status_text())]
        };
        gates.push(Gate::ran(
            "the gate build stays fresh",
            stale.is_empty(),
            stale.join("\n"),
        ));
    }

    let (perf_verdicts, perf_note, perf_ok) = if !plan.perf {
        let why = if release_skips_perf {
            "Skipped: the release tier leaves perf to the nightly tier (`cargo qa --tier nightly`)."
        } else {
            "Skipped (`--skip-perf`)."
        };
        (vec![], why.to_string(), true)
    } else if let Some(root) = stages.blocked(&perf_step) {
        gates.push(stages.skip(&perf_step, root.clone()));
        (vec![], format!("SKIPPED (after {root} failed)"), false)
    } else {
        let result = perf_tier(args.rebaseline, args.deep, &machine, &mut notes);
        join_perf(result, &mut gates)
    };

    // The guarded listing started after discovery; its notes keep their place in the report.
    let (guarded, listing_notes) = finish_guarded_listing(guarded_listing);
    notes.extend(listing_notes);

    let dirty = git(&["status", "--porcelain"]).is_some_and(|s| !s.is_empty());
    let mut mode = if args.deep { "deep" } else { "standard" }.to_string();
    if let Some(a) = &args.only {
        mode += &format!(", only {a}");
    }
    if args.all_stages {
        mode += ", all stages";
    }
    // In the release tier each test binary's time and each stage's time is held to its
    // allowance, and the report says how many tests the nightly tier holds.
    if args.tier == Some(Tier::Release)
        && !args.deep
        && let Some(a) = ALLOWANCES.get()
    {
        let (rows, note) = a.check(std::env::consts::OS, &binary_times());
        gates.extend(rows);
        notes.extend(note);
        let build: f64 = RECORDS
            .lock()
            .map(|r| {
                r.iter()
                    .filter(|r| r.label == "qa-gate build" || r.label == "build")
                    .map(|r| r.secs)
                    .sum()
            })
            .unwrap_or(0.0);
        if build_ok && !jobs_empty {
            gates.extend(a.check_stages(std::env::consts::OS, build, pool_secs));
        }
        notes.extend(a.nightly_note());
    }
    // In the nightly tier each binary's nightly-only count is the allowances file's.
    if args.tier == Some(Tier::Nightly)
        && build_ok
        && let Some(a) = ALLOWANCES.get()
    {
        let (counts, problems) = nightly_counts(&binaries);
        notes.extend(problems);
        let rows = a.check_nightly(&counts);
        let total: usize = counts.values().sum();
        gates.push(Gate::ran(
            "nightly-only counts",
            rows.is_empty(),
            format!("{total} nightly-only tests listed"),
        ));
        gates.extend(rows);
    }
    // A spent budget fails the run, whatever ran: the row names the stage it was spent in.
    let spent = SPENT_IN.get().cloned().or_else(|| {
        clock.spent().then(|| {
            RECORDS
                .lock()
                .ok()
                .and_then(|r| r.last().map(|r| r.label.clone()))
                .unwrap_or_else(|| "report".into())
        })
    });
    if let (Some(stage), Some(secs)) = (&spent, clock.budget_secs()) {
        gates.push(budget_row(secs, stage));
    } else if let Some((secs, target)) = clock.over_target() {
        gates.push(over_target_row(secs, target, &binary_times()));
    }
    let pass = report::overall(&gates, &areas, perf_ok);
    let rep = Report {
        revision: rdy_qa::release_preflight::recorded_revision(
            git(&["rev-parse", "--short", "HEAD"]).as_deref(),
            std::env::var("RDY_QA_SOURCE_REVISION").ok().as_deref(),
        )
        .unwrap_or_else(|| "unknown".into()),
        dirty,
        machine,
        mode,
        duration_secs: start.elapsed().as_secs_f64(),
        pass,
        gates,
        areas,
        perf: perf_verdicts,
        perf_note,
        failing_seeds: seeds,
        notes,
        guarded,
        os_excluded: report::os_excluded(),
        failed_binaries,
        timing: Timing {
            binaries: binary_times(),
            ..Timing::from_records(
                &RECORDS.lock().map(|r| r.clone()).unwrap_or_default(),
                std::env::var("RDY_QA_QUEUE_SECS")
                    .ok()
                    .and_then(|v| v.parse().ok()),
            )
        },
    };

    let dir = root().join("target/qa");
    std::fs::create_dir_all(&dir).expect("create target/qa");
    std::fs::write(dir.join("report.md"), report::markdown(&rep)).expect("write report.md");
    std::fs::write(dir.join("report.json"), report::json(&rep)).expect("write report.json");
    println!("{}", dir.join("report.md").display());
    println!("{}", if pass { "PASS" } else { "FAIL" });
    std::process::exit(gate_exit(pass, spent.is_some()));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Windows gate samples CPU and memory beside the gate and summarizes the samples of the
    /// test pool; it reads the pool's wall-clock interval from this one line.
    #[test]
    fn r700g_pool_interval_names_its_wall_clock() {
        let v: serde_json::Value =
            serde_json::from_str(&pool_interval_json(100.5, 160.25, 58, 2)).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"start_unix": 100.5, "end_unix": 160.25, "secs": 59.75,
                               "binaries": 58, "heavy_cap": 2})
        );
        assert!(!pool_interval_json(1.0, 2.0, 1, 1).contains('\n'));
        let now = unix_secs();
        assert!(now > 1.7e9, "{now}");
        assert_eq!(POOL_INTERVAL_FILE, "pool-interval.json");
    }

    fn parse(args: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(std::iter::once("qa-gate").chain(args.iter().copied()))
    }

    /// The test pool of `jobs` as main runs it, with a release preflight that waits until
    /// another binary has started (a hang guard of 60 s) and then passes, or refuses with
    /// `refusal`. Gives each job's result, the preflight's row and whether the release area
    /// runs, and the log of starts.
    fn pool_beside_preflight(
        jobs: &[&str],
        refusal: Option<&str>,
    ) -> (Vec<Option<String>>, (Gate, bool), Vec<String>) {
        use std::sync::mpsc;
        let (started, seen) = mpsc::channel::<String>();
        let log = Mutex::new(vec![]);
        let needs = |j: &&str| *j == RELEASE_AREA;
        let refusal = refusal.map(String::from);
        let preflight_log = &log;
        let check = PoolCheck {
            needs: &needs,
            check: Box::new(move || {
                let first = seen
                    .recv_timeout(Duration::from_secs(60))
                    .map_err(|_| "no other binary started beside the preflight".to_string())?;
                preflight_log
                    .lock()
                    .unwrap()
                    .push(format!("preflight after {first}"));
                refusal.map_or_else(|| Ok("abc1234".to_string()), Err)
            }),
        };
        let heavy = |j: &&str| !j.starts_with("workspace");
        let (out, result) = run_areas_checked(
            jobs,
            |_| false,
            BINARY_JOBS,
            heavy,
            2,
            Some(check),
            |j| {
                log.lock().unwrap().push(format!("start {j}"));
                // the preflight hears only the first start
                let _ = started.send(j.to_string());
                j.to_string()
            },
        );
        let row = after_preflight(result.expect("the preflight ran"));
        (out, row, log.into_inner().unwrap())
    }

    #[test]
    fn r6801_measured_blocker_does_not_hold_unrelated_jobs() {
        // The release preflight held the Windows pool's start: it ran on the main thread before
        // the pool. Its stand-in here passes only once another binary has started, so run
        // before the pool it would wait out its guard and refuse.
        let jobs = ["release", "cli", "workspace rdy-store/test/durability"];
        let (out, (row, runs), log) = pool_beside_preflight(&jobs, None);
        assert_eq!(row.name, "release preflight");
        assert!(row.pass, "{}", row.detail);
        assert_eq!(row.detail, "revision abc1234");
        assert!(runs);
        assert_eq!(
            out,
            jobs.iter().map(|j| Some(j.to_string())).collect::<Vec<_>>()
        );
        // an unrelated binary started first, and the release area waited for the preflight
        let at = |line: &str| log.iter().position(|l| l.starts_with(line)).expect(line);
        assert!(at("preflight after") < at("start release"), "{log:?}");
        let first = &log[0];
        assert!(
            first.starts_with("start ") && first != "start release",
            "{log:?}"
        );

        // a refused preflight: the release area never starts, its row fails with the refusal's
        // text, and the other binaries run
        let refusal = "bundle is 0.49.0, expected 0.49.1";
        let (out, (row, runs), log) = pool_beside_preflight(&jobs, Some(refusal));
        assert_eq!(
            (row.name.as_str(), row.pass, row.detail.as_str(), runs),
            ("release preflight", false, refusal, false)
        );
        assert_eq!(out[0], None);
        assert_eq!(
            out[1..],
            [Some(jobs[1].to_string()), Some(jobs[2].to_string())]
        );
        assert!(!log.contains(&"start release".to_string()), "{log:?}");
    }

    #[test]
    fn r6801_the_pool_start_line_splits_the_wait() {
        // the line that measures the main thread's wait before the pool, in its order: the
        // listing's launch, the area plan with the release preflight in it, then the jobs
        let start = PoolStart {
            listing: true,
            launch: 0.02,
            areas: 28.6,
            preflight: 28.5,
            jobs: 0.01,
        };
        assert_eq!(
            start.line(),
            "==> pool start: 28.6 s after the guarded listing started (listing launch 0.0 s, \
             area plan 28.6 s with release preflight 28.5 s, unit tests and job order 0.0 s)"
        );
        let none = PoolStart::default();
        assert_eq!(
            none.line(),
            "==> pool start: 0.0 s after discovery (listing launch 0.0 s, area plan 0.0 s with \
             release preflight 0.0 s, unit tests and job order 0.0 s)"
        );
    }

    #[test]
    fn tier4_the_gate_takes_the_workflow_flags() {
        let a = parse(&["--tier", "nightly"]).unwrap();
        assert_eq!(a.tier, Some(Tier::Nightly));
        assert_eq!(a.budget_secs, None, "the nightly tier needs no budget");
        let a = parse(&[
            "--tier",
            "release",
            "--budget-secs",
            "630",
            "--platform-tier",
            "windows",
        ])
        .unwrap();
        assert_eq!(a.platform_tier.map(PlatformTier::name), Some("windows"));
        let a = parse(&[
            "--tier",
            "release",
            "--budget-secs",
            "630",
            "--retry-failed",
            "target/qa/report.json",
        ])
        .unwrap();
        assert_eq!(
            a.retry_failed.as_deref(),
            Some(Path::new("target/qa/report.json"))
        );
        // the release tier needs its budget, and a retry runs on the same budget clock
        assert!(parse(&["--tier", "release"]).is_err());
        assert!(parse(&["--retry-failed", "target/qa/report.json"]).is_err());
        assert!(parse(&["--platform-tier", "plan9"]).is_err());
        // the budget is the target; the ceiling is the hard stop, twice the target by default
        let a = parse(&[
            "--tier",
            "release",
            "--budget-secs",
            "630",
            "--ceiling-secs",
            "900",
        ])
        .unwrap();
        assert_eq!((a.budget_secs, a.ceiling_secs), (Some(630), Some(900)));
        assert!(
            parse(&["--ceiling-secs", "900"]).is_err(),
            "a ceiling needs a target"
        );
        assert_eq!(CEILING_FACTOR, 2);
    }

    #[test]
    fn r59022_flake_links_need_retry_failed() {
        let base = ["--tier", "release", "--budget-secs", "630"];
        let with = |extra: &[&str]| parse(&[&base[..], extra].concat());
        assert!(with(&["--flake-links", "a/test/1=flake-7"]).is_err());
        let a = with(&[
            "--retry-failed",
            "target/qa/report.json",
            "--flake-links",
            "a/test/1=flake-7",
        ])
        .unwrap();
        let links = retry_links(&a).unwrap();
        assert_eq!(links.get("a/test/1").map(String::as_str), Some("flake-7"));
        // no flag: no links; a bad list is an error for the retry to refuse
        let a = with(&["--retry-failed", "target/qa/report.json"]).unwrap();
        assert!(retry_links(&a).unwrap().is_empty());
        let a = with(&["--retry-failed", "r.json", "--flake-links", "nope"]).unwrap();
        assert_eq!(
            retry_links(&a).unwrap_err(),
            "--flake-links: nope is not <binary>=<issue id>"
        );
    }

    #[test]
    fn tier5_the_release_tier_leaves_perf_to_the_nightly_tier() {
        assert!(release_skips_perf(Some(Tier::Release), None));
        assert!(release_skips_perf(Some(Tier::Release), Some("cli")));
        assert!(!release_skips_perf(Some(Tier::Release), Some("perf")));
        assert!(!release_skips_perf(Some(Tier::Nightly), None));
        assert!(!release_skips_perf(None, None));
    }

    #[test]
    fn tier4_the_windows_tier_is_in_the_allowances_file() {
        let a = Allowances::parse(&std::fs::read_to_string(allowances_path()).unwrap()).unwrap();
        let keys = a.platform_tier(PlatformTier::Windows.name()).unwrap();
        for key in [
            "rdy-store/lib/rdy_store",
            "rdy-daemon/lib/rdy_daemon",
            "rdy-cli/bin/rdy",
            "rdy-qa/test/store",
            "rdy-qa/test/daemon",
            "rdy-qa/test/wc",
            "rdy-qa/test/release",
            "rdy-qa/test/mcp",
            "rdy-mcp/test/windows_contract",
        ] {
            assert!(keys.contains(key), "the windows tier lacks {key}");
        }
        for key in [
            "rdy-engine/lib/rdy_engine",
            "rdy-qa/test/render",
            "rdy-qa/test/views",
        ] {
            assert!(!keys.contains(key), "{key} runs on Windows at night only");
        }
        // every platform's stages fit 80 % of the gate line
        assert_eq!(a.stage_problems(), Vec::<String>::new());
    }

    #[test]
    fn r6404_windows_tier_runs_the_mcp_area() {
        let a = Allowances::parse(&std::fs::read_to_string(allowances_path()).unwrap()).unwrap();
        let keys = a.platform_tier(PlatformTier::Windows.name()).unwrap();
        assert!(
            keys.contains("rdy-qa/test/mcp"),
            "the windows tier lacks the mcp area"
        );
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(allowances_path()).unwrap()).unwrap();
        let secs = raw["platforms"]["windows"]["rdy-qa/test/mcp"]
            .as_u64()
            .unwrap_or(0);
        assert!(secs > 0, "the windows mcp allowance must be positive");
    }

    /// A qa-perf child that ended with `code`.
    fn perf_child(code: i32, stdout: &str, stderr: &str) -> ChildOutput {
        ChildOutput {
            ok: code == 0,
            code: Some(code),
            stdout: stdout.into(),
            stderr: stderr.into(),
            dropped: 0,
            timed_out: false,
        }
    }

    const PERF_ROWS: &str = r#"[{"op":"cold_open","median_ms":1.0,"p95_ms":1.0,"runs":5}]"#;

    /// A baseline of class `m` in which `cold_open` took `median_ms`.
    fn perf_classes(median_ms: f64) -> Classes {
        let m = Measure {
            op: "cold_open".into(),
            median_ms,
            p95_ms: median_ms,
            runs: 5,
        };
        let base = perf::merge_baseline(None, "m", &[m]);
        Classes::from([("m".to_string(), base)])
    }

    /// The perf result of `out` as it joins the gates, and the gates and notes it added; a run
    /// that writes the baseline panics.
    fn judged(
        out: &ChildOutput,
        rebaseline: bool,
        base_ms: f64,
    ) -> (PerfResult, Vec<Gate>, Vec<String>) {
        let (mut gates, mut notes) = (Vec::new(), Vec::new());
        let result = perf_result(
            out,
            rebaseline,
            false,
            "m",
            || Ok(perf_classes(base_ms)),
            |_| panic!("the baseline was written"),
            &mut notes,
        );
        let result = join_perf(result, &mut gates);
        (result, gates, notes)
    }

    fn rows_of(gates: &[Gate]) -> Vec<(&str, String, &str)> {
        gates
            .iter()
            .map(|g| (g.name.as_str(), report::gate_result(g), g.detail.as_str()))
            .collect()
    }

    #[test]
    fn r65016_exit_3_compares_the_rows_and_fails_a_perf_gate_row() {
        let out = perf_child(3, PERF_ROWS, "working\nthe sync error\n\n");
        let ((verdicts, note, ok), gates, _) = judged(&out, false, 1.0);
        let why = "qa-perf exited with exit 3: the sync error";
        assert_eq!(verdicts.len(), 1);
        assert_eq!(
            (
                verdicts[0].op.as_str(),
                verdicts[0].status,
                verdicts[0].baseline_ms
            ),
            ("cold_open", perf::Status::Pass, Some(1.0))
        );
        assert_eq!((note.as_str(), ok), (why, false));
        assert_eq!(
            rows_of(&gates),
            [("perf (qa-perf)", "FAIL".to_string(), why)]
        );
    }

    /// A failing perf row names the failure itself, so no gate row is added.
    #[test]
    fn r65016_a_failing_perf_row_needs_no_gate_row() {
        let out = perf_child(3, PERF_ROWS, "the sync error\n");
        let ((verdicts, _, ok), gates, _) = judged(&out, false, 0.1);
        assert_eq!(verdicts[0].status, perf::Status::Regressed);
        assert!(!ok);
        assert!(gates.is_empty(), "{gates:?}");
        let out = perf_child(0, PERF_ROWS, "");
        let ((_, _, ok), gates, _) = judged(&out, false, 1.0);
        assert!(ok);
        assert!(gates.is_empty(), "{gates:?}");
    }

    #[test]
    fn r65016_exit_1_fails_a_perf_gate_row() {
        let out = perf_child(1, PERF_ROWS, "working\nthe workload error\n");
        let ((verdicts, note, ok), gates, _) = judged(&out, false, 1.0);
        let why = "qa-perf exited with exit 1: the workload error";
        assert!(verdicts.is_empty(), "exit 1 has no rows");
        assert_eq!((note.as_str(), ok), (why, false));
        assert_eq!(
            rows_of(&gates),
            [("perf (qa-perf)", "FAIL".to_string(), why)]
        );
        let ((_, note, _), _, _) = judged(&perf_child(1, "", ""), false, 1.0);
        assert_eq!(note, "qa-perf exited with exit 1", "no stderr, no colon");
    }

    /// Exit 3 with nothing to compare keeps the reason in the report's notes.
    #[test]
    fn r65016_exit_3_without_rows_keeps_both_reasons() {
        let out = perf_child(3, "[]", "the sync error\n");
        let ((verdicts, note, ok), gates, notes) = judged(&out, false, 1.0);
        assert!(verdicts.is_empty() && !ok);
        assert_eq!(note, "qa-perf exited with exit 3: the sync error");
        assert_eq!(notes, ["qa-perf measured nothing"]);
        assert_eq!(gates.len(), 1);
    }

    #[test]
    fn r65016_a_failed_run_never_rewrites_the_baseline() {
        let out = perf_child(3, PERF_ROWS, "the sync error\n");
        let ((verdicts, _, ok), _, notes) = judged(&out, true, 1.0);
        assert_eq!(verdicts[0].status, perf::Status::Pass);
        assert!(!ok);
        assert!(
            notes.contains(&"The baseline was not rewritten: qa-perf failed.".to_string()),
            "{notes:?}"
        );
    }

    /// A test binary that writes 30 lines to stdout and one to stderr, then sleeps well past the
    /// shortened deadline. With an argument it ends at once.
    const HUNG_STUB: &str = r#"
        fn main() {
            if std::env::args().len() > 1 {
                return;
            }
            for n in 1..=30 {
                println!("stuck line {n}");
            }
            eprintln!("last words");
            // test-hygiene: allow wait the stub must outlive the deadline, and ends if nothing stops it
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    "#;

    /// Builds [`HUNG_STUB`] in `dir` and starts it once, so that its first start under the
    /// deadline is not the system's first sight of it.
    fn hung_stub(dir: &Path) -> PathBuf {
        stub(dir, "hung_stub", HUNG_STUB)
    }

    /// Builds `program`, which ends at once when it gets an argument, as `name` in `dir`.
    fn stub(dir: &Path, name: &str, program: &str) -> PathBuf {
        stub_with(dir, name, program, &[])
    }

    /// [`stub`] with the rustc `flags` too.
    fn stub_with(dir: &Path, name: &str, program: &str, flags: &[&str]) -> PathBuf {
        let source = dir.join(format!("{name}.rs"));
        std::fs::write(&source, program).expect("write the stub");
        let exe = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        let built = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()))
            .arg("--edition=2021")
            .args(flags)
            .arg(&source)
            .arg("-o")
            .arg(&exe)
            .status()
            .expect("run rustc");
        assert!(built.success(), "the stub did not build");
        let warm = Command::new(&exe).arg("warm").status().expect("warm start");
        assert!(warm.success());
        exe
    }

    /// A test binary that prints the variables that place a person and their toolchain, and
    /// whether the home it was given holds a meta project.
    const PERSON_STUB: &str = r#"
        fn main() {
            if std::env::args().len() > 1 {
                return;
            }
            let get = |k: &str| std::env::var(k).unwrap_or_else(|_| "<unset>".into());
            for k in ["HOME", "USERPROFILE", "XDG_CONFIG_HOME", "CARGO_HOME", "RUSTUP_HOME", "SSH_AUTH_SOCK"] {
                println!("{k}={}", get(k));
            }
            println!("meta={}", std::path::Path::new(&get("HOME")).join(".rdy").join("meta").exists());
        }
    "#;

    #[test]
    fn r66023_the_gate_gives_each_test_binary_an_empty_person_home() {
        let dir = tempfile::tempdir().expect("temp dir");
        let bin = TestBinary {
            package: "rdy-qa".into(),
            kind: "test".into(),
            name: "mcp".into(),
            path: stub(dir.path(), "person_stub", PERSON_STUB),
        };
        // the account that runs the gate: its home holds a person layer and an agent
        let account = dir.path().join("account");
        std::fs::create_dir_all(account.join(".rdy").join("meta")).expect("a meta project");
        let at = account.to_string_lossy().into_owned();
        let mut env = AreaEnv {
            cwd: dir.path().to_path_buf(),
            ..AreaEnv::default()
        };
        for k in ["HOME", "USERPROFILE", "XDG_CONFIG_HOME", "SSH_AUTH_SOCK"] {
            env.vars.insert(k.into(), at.clone());
        }
        env.vars.insert("RUSTUP_HOME".into(), "kept-rustup".into());
        let envs = BTreeMap::from([(canonical(&bin.path), env)]);
        let args = parse(&[]).expect("a run with no budget");
        let launch = Launch {
            args: &args,
            envs: &envs,
            tmp_root: None,
            heavy_threads: None,
            unbudgeted: UNBUDGETED_BINARY_DEADLINE,
        };
        let (out, _) = launch.run(&bin, "rdy-qa mcp");
        assert!(out.ok, "{}", out.combined());
        let seen: BTreeMap<&str, &str> = out
            .stdout
            .lines()
            .filter_map(|l| l.split_once('='))
            .collect();
        assert_ne!(seen["HOME"], at, "{seen:?}");
        assert_eq!(seen["USERPROFILE"], seen["HOME"], "{seen:?}");
        assert!(
            Path::new(seen["XDG_CONFIG_HOME"]).starts_with(seen["HOME"]),
            "{seen:?}"
        );
        assert_eq!(seen["meta"], "false", "{seen:?}");
        assert_eq!(seen["SSH_AUTH_SOCK"], "<unset>", "{seen:?}");
        // the toolchain stays where the account had it, named or by its default place
        assert_eq!(
            Path::new(seen["CARGO_HOME"]),
            account.join(".cargo"),
            "{seen:?}"
        );
        assert_eq!(seen["RUSTUP_HOME"], "kept-rustup", "{seen:?}");
        // the home goes with the run
        assert!(!Path::new(seen["HOME"]).exists(), "{seen:?}");
    }

    /// A test binary that prints the arguments it was started with.
    const ARGS_STUB: &str = r#"
        fn main() {
            let args: Vec<String> = std::env::args().skip(1).collect();
            println!("args=[{}]", args.join(" "));
        }
    "#;

    #[test]
    fn r6813_heavy_test_threads_knob() {
        // unset and empty start every binary as before; a number from 1 to 64 is taken
        assert_eq!(heavy_test_threads(None), Ok(None));
        assert_eq!(heavy_test_threads(Some("")), Ok(None));
        assert_eq!(heavy_test_threads(Some("8")), Ok(Some(8)));
        assert_eq!(heavy_test_threads(Some("1")), Ok(Some(1)));
        assert_eq!(heavy_test_threads(Some("64")), Ok(Some(64)));
        // anything else is refused at the gate's start, and the message names the variable
        for bad in [
            "0",
            "65",
            "-1",
            "+8",
            "8.0",
            "eight",
            " 8",
            "8 ",
            "1e1",
            "99999999999999999999",
        ] {
            let e = heavy_test_threads(Some(bad)).expect_err(bad);
            assert!(e.contains(HEAVY_TEST_THREADS_VAR), "{bad}: {e}");
            assert!(e.contains(&format!("{bad:?}")), "{bad}: {e}");
        }

        // the arguments: the number goes to the heavy rdy-qa areas only
        assert!(area_test_args("rdy-qa", "test", "daemon", None).is_empty());
        assert_eq!(
            area_test_args("rdy-qa", "test", "daemon", Some(8)),
            ["--test-threads", "8"]
        );
        assert!(area_test_args("rdy-engine", "test", "hub_sync", Some(8)).is_empty());
        assert!(area_test_args("rdy-qa", "lib", "rdy_qa", Some(8)).is_empty());

        // started for real: the heavy binary gets the arguments, the others and an unset run none
        let dir = tempfile::tempdir().expect("temp dir");
        let exe = stub(dir.path(), "args_stub", ARGS_STUB);
        let env = AreaEnv {
            cwd: dir.path().to_path_buf(),
            ..AreaEnv::default()
        };
        let envs = BTreeMap::from([(canonical(&exe), env)]);
        let args = parse(&[]).expect("a run with no budget");
        let saw = |package: &str, kind: &str, threads: Option<usize>| {
            let bin = TestBinary {
                package: package.into(),
                kind: kind.into(),
                name: "daemon".into(),
                path: exe.clone(),
            };
            let launch = Launch {
                args: &args,
                envs: &envs,
                tmp_root: None,
                heavy_threads: threads,
                unbudgeted: UNBUDGETED_BINARY_DEADLINE,
            };
            let (out, _) = launch.run(&bin, "rdy-qa daemon");
            assert!(out.ok, "{}", out.combined());
            out.stdout.trim().to_string()
        };
        assert_eq!(saw("rdy-qa", "test", None), "args=[]");
        assert_eq!(saw("rdy-qa", "test", Some(8)), "args=[--test-threads 8]");
        assert_eq!(saw("rdy-store", "test", Some(8)), "args=[]");
    }

    #[test]
    fn r65017_a_binary_past_the_unbudgeted_deadline_fails_by_name() {
        let dir = tempfile::tempdir().expect("temp dir");
        let bin = TestBinary {
            package: "rdy-qa".into(),
            kind: "test".into(),
            name: "mcp".into(),
            path: hung_stub(dir.path()),
        };
        let env = AreaEnv {
            cwd: dir.path().to_path_buf(),
            ..AreaEnv::default()
        };
        let envs = BTreeMap::from([(canonical(&bin.path), env)]);
        let args = parse(&[]).expect("a run with no budget");
        let launch = Launch {
            args: &args,
            envs: &envs,
            tmp_root: None,
            heavy_threads: None,
            // test-hygiene: allow wait the deadline under test; the stub writes at once and never ends in it
            unbudgeted: Duration::from_secs(5),
        };
        let (out, _) = launch.run(&bin, "rdy-qa mcp");
        assert!(out.timed_out && !out.ok, "{}", out.combined());

        let row = launch
            .hung_row("rdy-qa mcp", Some(&bin), &out)
            .expect("a row");
        assert_eq!(row.name, "rdy-qa mcp");
        assert_eq!(report::gate_result(&row), "FAIL");
        // the timeout, then the last 20 lines of the binary's output, without the gate's own line
        let mut want = vec!["timed out after 5 s".to_string()];
        want.extend((12..=30).map(|n| format!("stuck line {n}")));
        want.push("last words".into());
        assert_eq!(row.detail, want.join("\n"));

        let mut areas = vec![];
        let run = report::parse_cargo_test(&out.combined());
        report::add_run_with_exit(&mut areas, "mcp", out.ok, &out.status_text(), run);
        assert!(!report::area_ok(&areas[0]));
        // a binary that ended by itself has no such row
        assert!(
            launch
                .hung_row("rdy-qa mcp", Some(&bin), &ChildOutput::default())
                .is_none()
        );
    }

    /// A libtest binary: three tests that end at once and one that sleeps past the shortened
    /// deadline, last in name order so that one test thread also reaches the others first.
    const HUNG_TESTS: &str = r#"
        #[test]
        fn a_passes() {}
        #[test]
        #[ignore = "needs nothing"]
        fn b_ignored() {}
        #[test]
        #[should_panic]
        fn c_panics() {
            panic!("expected");
        }
        #[test]
        fn z_sleeps() {
            // test-hygiene: allow wait the test must outlive the deadline, and ends if nothing stops it
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    "#;

    /// The row of [`HUNG_TESTS`], run and stopped at a shortened deadline.
    fn hung_tests_row() -> Gate {
        let dir = tempfile::tempdir().expect("temp dir");
        let bin = TestBinary {
            package: "rdy-qa".into(),
            kind: "test".into(),
            name: "mcp".into(),
            path: stub_with(dir.path(), "hung_tests", HUNG_TESTS, &["--test"]),
        };
        let env = AreaEnv {
            cwd: dir.path().to_path_buf(),
            ..AreaEnv::default()
        };
        let envs = BTreeMap::from([(canonical(&bin.path), env)]);
        let args = parse(&[]).expect("a run with no budget");
        let launch = Launch {
            args: &args,
            envs: &envs,
            tmp_root: None,
            heavy_threads: None,
            // test-hygiene: allow wait the deadline under test; the other tests end at once
            unbudgeted: Duration::from_secs(5),
        };
        let (out, _) = launch.run(&bin, "rdy-qa mcp");
        assert!(out.timed_out && !out.ok, "{}", out.combined());
        launch
            .hung_row("rdy-qa mcp", Some(&bin), &out)
            .expect("a row")
    }

    /// The part of the row's detail that names the one unfinished test of [`HUNG_TESTS`].
    const HUNG_TESTS_NAMED: &str = "1 of 4 listed tests have no result:\nz_sleeps\n";

    #[test]
    fn a_stopped_binary_names_its_tests_with_no_result() {
        let row = hung_tests_row();
        eprintln!("the row's detail:\n{}", row.detail);
        let head = format!("timed out after 5 s\n{HUNG_TESTS_NAMED}running 4 tests\n");
        assert!(row.detail.starts_with(&head), "{}", row.detail);
    }

    #[test]
    fn the_names_of_a_stopped_binary_reach_both_reports() {
        let rep = Report {
            revision: "r".into(),
            dirty: false,
            machine: "m".into(),
            mode: "full".into(),
            duration_secs: 0.0,
            pass: false,
            gates: vec![hung_tests_row()],
            areas: vec![],
            perf: vec![],
            perf_note: String::new(),
            failing_seeds: vec![],
            notes: vec![],
            guarded: BTreeMap::new(),
            os_excluded: vec![],
            timing: Timing::default(),
            failed_binaries: vec![],
        };
        let md = report::markdown(&rep);
        assert!(md.contains(HUNG_TESTS_NAMED), "{md}");
        let json: serde_json::Value = serde_json::from_str(&report::json(&rep)).unwrap();
        let detail = json["gates"][0]["detail"].as_str().expect("a detail");
        assert!(detail.contains(HUNG_TESTS_NAMED), "{detail}");
    }

    /// A test binary whose `--list` names three tests; built with `--cfg broken`, it fails.
    const LIST_STUB: &str = r#"
        fn main() {
            if std::env::args().any(|a| a == "--list") {
                if cfg!(broken) {
                    std::process::exit(3);
                }
                println!("a_done: test\nb_waits: test\nc_slow: test\n\n3 tests, 0 benchmarks");
            }
        }
    "#;

    #[test]
    fn a_stopped_binary_row_lists_the_slow_first_and_says_why_it_cannot_list() {
        let dir = tempfile::tempdir().expect("temp dir");
        let binary = |name: &str, flags: &[&str]| TestBinary {
            package: "rdy-qa".into(),
            kind: "test".into(),
            name: "mcp".into(),
            path: stub_with(dir.path(), name, LIST_STUB, flags),
        };
        let listed = binary("list_stub", &[]);
        let broken = binary("broken_list_stub", &["--cfg", "broken"]);
        let envs = BTreeMap::new();
        let args = parse(&[]).expect("a run with no budget");
        let launch = Launch {
            args: &args,
            envs: &envs,
            tmp_root: None,
            heavy_threads: None,
            unbudgeted: UNBUDGETED_BINARY_DEADLINE,
        };
        let detail = |bin: &TestBinary, stdout: &str| {
            let out = ChildOutput {
                stdout: stdout.into(),
                timed_out: true,
                ..ChildOutput::default()
            };
            launch
                .hung_row("rdy-qa mcp", Some(bin), &out)
                .expect("a row")
                .detail
        };
        let timeout = format!("timed out after {} s", UNBUDGETED_BINARY_DEADLINE.as_secs());
        let slow = "test a_done ... ok\ntest c_slow has been running for over 60 seconds";
        assert_eq!(
            detail(&listed, slow),
            format!(
                "{timeout}\n2 of 3 listed tests have no result:\n\
                 c_slow (running for over 60 seconds)\nb_waits\n{slow}"
            )
        );
        let all = "test a_done ... ok\ntest b_waits ... ok\ntest c_slow ... ok";
        assert_eq!(
            detail(&listed, all),
            format!("{timeout}\nevery listed test has a result\n{all}")
        );
        assert_eq!(
            detail(&broken, "stuck"),
            format!("{timeout}\nthe tests of this binary could not be listed: exit 3\nstuck")
        );
    }

    #[test]
    fn r65017_a_budget_keeps_the_clock_as_the_deadline() {
        let fixed = Duration::from_secs(600);
        assert_eq!(binary_deadline(UNBOUNDED, fixed), fixed);
        for left in [
            Duration::ZERO,
            Duration::from_secs(60),
            Duration::from_secs(7200),
        ] {
            assert_eq!(binary_deadline(left, fixed), left);
        }
    }
}
