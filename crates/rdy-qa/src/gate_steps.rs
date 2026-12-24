//! The gate's prerequisite steps (the locked dependency fetch, then the release build), its format
//! check (one workspace member at a time) and its structured test discovery: Cargo's artifact
//! record names each test executable, and the gate lists each one directly, with no shell.
//!
//! Each stage is a [`GateStep`]: it names the steps it needs, and a failed step skips them
//! ([`Stages`], [`run_steps`]) unless the gate runs with `--all-stages`. Each child runs under a
//! wall-clock deadline ([`run_stage`]); past it the child's process group gets TERM, then KILL
//! after [`KILL_GRACE`], and the row names the stage.
use crate::platform::ProcessGroup;
use crate::report::{self, Gate};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A gate step's id: the name of its report row.
pub type StepId = String;

/// One stage of the gate: its report row, the steps it needs, and its child's deadline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateStep {
    pub id: StepId,
    /// The steps this one needs. When one of them failed or was skipped, this one is skipped.
    pub after: Vec<StepId>,
    /// The wall-clock limit of each child this step starts.
    pub deadline: Duration,
}

impl GateStep {
    pub fn new(id: impl Into<StepId>, after: &[&str], deadline: Duration) -> Self {
        Self {
            id: id.into(),
            after: after.iter().map(|s| s.to_string()).collect(),
            deadline,
        }
    }
}

/// The steps that failed or were skipped, each with the failed step at its root.
#[derive(Debug, Default)]
pub struct Stages {
    all_stages: bool,
    broken: BTreeMap<StepId, StepId>,
}

impl Stages {
    /// `all_stages`: run every step whatever failed before it (`--all-stages`).
    pub fn new(all_stages: bool) -> Self {
        Self {
            all_stages,
            broken: BTreeMap::new(),
        }
    }

    /// The failed step that keeps `step` from running, if any. With `--all-stages`, none.
    pub fn blocked(&self, step: &GateStep) -> Option<StepId> {
        if self.all_stages {
            return None;
        }
        step.after
            .iter()
            .find_map(|dep| self.broken.get(dep).cloned())
    }

    /// Records the result of a step that ran.
    pub fn record(&mut self, step: &GateStep, ok: bool) {
        if !ok {
            self.broken.insert(step.id.clone(), step.id.clone());
        }
    }

    /// Records `step` as skipped after the failed step `root`, and returns its report row.
    pub fn skip(&mut self, step: &GateStep, root: StepId) -> Gate {
        eprintln!("==> {}: SKIPPED (after {root} failed)", step.id);
        self.broken.insert(step.id.clone(), root.clone());
        Gate::skipped(&step.id, root)
    }
}

/// Runs `steps` in order through `run` (step in, success and output back), skipping each step
/// whose dependency failed or was skipped (unless `all_stages`). One report row per step; a
/// failed row keeps the tail of its output.
pub fn run_steps(
    steps: &[GateStep],
    all_stages: bool,
    mut run: impl FnMut(&GateStep) -> (bool, String),
) -> Vec<Gate> {
    let mut stages = Stages::new(all_stages);
    steps
        .iter()
        .map(|step| match stages.blocked(step) {
            Some(root) => stages.skip(step, root),
            None => {
                let (ok, out) = run(step);
                stages.record(step, ok);
                Gate::ran(&step.id, ok, fail_tail(ok, &out))
            }
        })
        .collect()
}

/// How long a child past its deadline has, after TERM, before KILL.
pub const KILL_GRACE: Duration = Duration::from_secs(10);

/// The run's one clock, from one start, the builds included, with two numbers: the target
/// (`--budget-secs`) and the ceiling (`--ceiling-secs`, by default twice the target). A run past
/// its target finishes and the report gets a warning row ([`over_target_row`]); the ceiling is
/// the hard stop: a child's deadline is the time left before it ([`Clock::left`]), and a run that
/// reaches it exits [`BUDGET_EXIT`]. With no ceiling, a child has no deadline.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    start: Instant,
    target: Option<Duration>,
    ceiling: Option<Duration>,
}

/// How many times the target the ceiling is, when the run names no ceiling.
pub const CEILING_FACTOR: u32 = 2;

impl Clock {
    /// A clock that starts now, with `target` and `ceiling` for the whole run.
    pub fn new(target: Option<Duration>, ceiling: Option<Duration>) -> Self {
        Self::started(Instant::now(), target, ceiling)
    }

    /// A clock that started at `start`, with `target` and `ceiling` for the whole run. With a
    /// target and no ceiling, the ceiling is [`CEILING_FACTOR`] times the target.
    pub fn started(start: Instant, target: Option<Duration>, ceiling: Option<Duration>) -> Self {
        let ceiling = ceiling.or_else(|| target.map(|t| t * CEILING_FACTOR));
        Self {
            start,
            target,
            ceiling,
        }
    }

    /// The time left before the ceiling, never below zero. With no ceiling, [`UNBOUNDED`].
    pub fn left(&self) -> Duration {
        self.ceiling
            .map_or(UNBOUNDED, |b| b.saturating_sub(self.start.elapsed()))
    }

    /// Whether the ceiling is reached: the run stops.
    pub fn spent(&self) -> bool {
        self.ceiling.is_some() && self.left().is_zero()
    }

    /// The ceiling in whole seconds, when there is one.
    pub fn budget_secs(&self) -> Option<u64> {
        self.ceiling.map(|b| b.as_secs())
    }

    /// The target in whole seconds, when there is one.
    pub fn target_secs(&self) -> Option<u64> {
        self.target.map(|t| t.as_secs())
    }

    /// The seconds since the start and the target, when the run is past its target.
    pub fn over_target(&self) -> Option<(f64, u64)> {
        let elapsed = self.start.elapsed();
        self.target
            .filter(|t| elapsed > *t)
            .map(|t| (elapsed.as_secs_f64(), t.as_secs()))
    }
}

/// The name of the warning row of a run past its time target.
pub const OVER_TARGET_ROW: &str = "OVER TARGET";

/// The warning row of a run that took `secs` seconds against a target of `target` seconds, with
/// its five slowest binaries (`slowest`, slowest first). The verdict stays as it is.
pub fn over_target_row(secs: f64, target: u64, slowest: &[(String, f64)]) -> Gate {
    let names: Vec<String> = slowest
        .iter()
        .take(5)
        .map(|(k, s)| format!("{k} {s:.1} s"))
        .collect();
    Gate::warn(
        OVER_TARGET_ROW,
        format!(
            "OVER TARGET: {secs:.0} s, target {target} s; slowest binaries: {}",
            if names.is_empty() {
                "none ran".to_string()
            } else {
                names.join(", ")
            }
        ),
    )
}

/// The time `ps` gives as a process's elapsed time, `[[dd-]hh:]mm:ss`.
pub fn parse_etime(text: &str) -> Option<Duration> {
    let text = text.trim();
    let (days, rest) = match text.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, text),
    };
    let mut secs = 0u64;
    let parts: Vec<&str> = rest.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    for p in parts {
        secs = secs * 60 + p.parse::<u64>().ok()?;
    }
    Some(Duration::from_secs(days * 86_400 + secs))
}

/// How long ago this process started. Under `cargo qa`, Cargo builds `qa-gate` and then runs
/// it in its own process (an exec on Unix), so this is the time since `cargo qa` started, and
/// the run's clock covers that build too. None when `ps` does not say; on Windows, where Cargo
/// starts the gate as a child, the clock starts with the gate.
pub fn process_elapsed() -> Option<Duration> {
    #[cfg(unix)]
    {
        let pid = std::process::id().to_string();
        let out = Command::new("ps")
            .args(["-o", "etime=", "-p", &pid])
            .output()
            .ok()?;
        parse_etime(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The deadline of a child with no clock above it: [`run_stage`] then waits for it to end.
pub const UNBOUNDED: Duration = Duration::MAX;

/// The deadline of each test binary of the pool in a run with no budget, so one hung binary
/// fails by name and the others still report. A fixed limit by judgement, far above the slowest
/// area binary.
pub const UNBUDGETED_BINARY_DEADLINE: Duration = Duration::from_secs(3600);

/// The gate's exit code when the run's budget is spent.
pub const BUDGET_EXIT: i32 = 30;

/// The name of the report row of a spent budget.
pub const BUDGET_ROW: &str = "BUDGET";

/// The failed row of a run whose budget of `secs` seconds was spent in `stage`.
pub fn budget_row(secs: u64, stage: &str) -> Gate {
    Gate::ran(
        BUDGET_ROW,
        false,
        format!("BUDGET: {secs} s spent in stage {stage}"),
    )
}

/// The gate's exit code: [`BUDGET_EXIT`] when the budget is spent, else 0 for a passing report
/// and 1 for a failing one.
pub fn gate_exit(pass: bool, budget_spent: bool) -> i32 {
    if budget_spent {
        BUDGET_EXIT
    } else {
        report::exit_code(pass)
    }
}

/// What a child that the gate does not start returns: the budget is spent.
pub fn not_started(stage: &str) -> ChildOutput {
    ChildOutput {
        stderr: format!("{stage}: not started, the run's budget is spent\n"),
        timed_out: true,
        ..ChildOutput::default()
    }
}

/// The seconds each test binary may take on each platform: `gate-allowances.json` beside the
/// rdy-qa manifest, `{"schema": 1, "platforms": {"<os>": {"<package>/<kind>/<name>": <secs>}}}`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Allowances {
    pub platforms: BTreeMap<String, BTreeMap<String, f64>>,
    /// Each platform's two stage allowances, in seconds: the builds and the test pool.
    pub stages: BTreeMap<String, StageAllowance>,
    /// The tests of each binary that run in the nightly tier only (`mod nightly`), by binary key.
    pub nightly_only: BTreeMap<String, usize>,
}

/// One platform's stage allowances, in seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StageAllowance {
    /// The builds: the gate's own build and the one test build.
    pub build: f64,
    /// The test pool: every test binary of the tier.
    pub tests: f64,
}

/// How many times its allowance a stage may take before its row fails.
pub const STAGE_FACTOR: f64 = 1.25;

/// The gate line of one platform's gate job, in seconds (`release/gate-budget.json`, `gate`).
pub const GATE_LINE_SECS: f64 = 660.0;

/// The share of the gate line that a platform's two stage allowances may hold together.
pub const STAGE_SHARE: f64 = 0.8;

/// How many times its allowance a binary may take before it gets a warning row that names it.
pub const ALLOWANCE_FACTOR: f64 = 2.0;

/// How many times its allowance a binary may take before its row fails: past it, it is a hang.
pub const HANG_FACTOR: f64 = 4.0;

/// A hang also needs this many seconds past the allowance, so a short binary slowed by a busy
/// machine (18 s allowance, 78 s under six parallel jobs) warns and does not fail.
pub const HANG_FLOOR_SECS: f64 = 300.0;

/// The time past which a binary with allowance `a` counts as a hang.
fn hang_limit(a: f64) -> f64 {
    (HANG_FACTOR * a).max(a + HANG_FLOOR_SECS)
}

impl Allowances {
    /// Reads the allowances file text.
    pub fn parse(text: &str) -> Result<Allowances, String> {
        let v: serde_json::Value =
            serde_json::from_str(text).map_err(|e| format!("gate-allowances.json: {e}"))?;
        if v["schema"] != 1 {
            return Err("gate-allowances.json: schema is not 1".into());
        }
        let mut platforms = BTreeMap::new();
        for (os, list) in v["platforms"]
            .as_object()
            .ok_or("gate-allowances.json: no platforms")?
        {
            let mut secs = BTreeMap::new();
            for (key, s) in list
                .as_object()
                .ok_or_else(|| format!("gate-allowances.json: {os} is not a map"))?
            {
                let s = s
                    .as_f64()
                    .filter(|s| *s > 0.0)
                    .ok_or_else(|| format!("gate-allowances.json: {os} {key} is not a time"))?;
                secs.insert(key.clone(), s);
            }
            platforms.insert(os.clone(), secs);
        }
        let mut stages = BTreeMap::new();
        if let Some(list) = v.get("stages") {
            for (os, s) in list
                .as_object()
                .ok_or("gate-allowances.json: stages is not a map")?
            {
                let secs = |name: &str| {
                    s[name].as_f64().filter(|s| *s > 0.0).ok_or_else(|| {
                        format!("gate-allowances.json: stages {os} {name} is not a time")
                    })
                };
                stages.insert(
                    os.clone(),
                    StageAllowance {
                        build: secs("build")?,
                        tests: secs("tests")?,
                    },
                );
            }
        }
        let mut nightly_only = BTreeMap::new();
        if let Some(list) = v.get("nightly_only") {
            for (key, n) in list
                .as_object()
                .ok_or("gate-allowances.json: nightly_only is not a map")?
            {
                let n = n.as_u64().filter(|n| *n > 0).ok_or_else(|| {
                    format!("gate-allowances.json: nightly_only {key} is not a count")
                })?;
                nightly_only.insert(key.clone(), n as usize);
            }
        }
        Ok(Allowances {
            platforms,
            stages,
            nightly_only,
        })
    }

    /// The platforms whose two stage allowances hold more than [`STAGE_SHARE`] of the gate line,
    /// each with its sum; and the platforms of `platforms` with no stage allowances.
    pub fn stage_problems(&self) -> Vec<String> {
        let mut problems = vec![];
        for os in self.platforms.keys() {
            match self.stages.get(os) {
                None => problems.push(format!("{os} has no stage allowances")),
                Some(s) if s.build + s.tests > STAGE_SHARE * GATE_LINE_SECS => problems.push(format!(
                    "{os}: build {:.0} s and tests {:.0} s make {:.0} s, more than {:.0} s ({:.0} % of the {GATE_LINE_SECS:.0} s gate line)",
                    s.build,
                    s.tests,
                    s.build + s.tests,
                    STAGE_SHARE * GATE_LINE_SECS,
                    STAGE_SHARE * 100.0
                )),
                Some(_) => {}
            }
        }
        problems
    }

    /// The warning rows of the stages of `os` that ran more than [`STAGE_FACTOR`] times their
    /// allowance: `build` and `tests` are the seconds each took. Nothing when `os` has none.
    pub fn check_stages(&self, os: &str, build: f64, tests: f64) -> Vec<Gate> {
        let Some(a) = self.stages.get(os) else {
            return vec![];
        };
        [("build", build, a.build), ("tests", tests, a.tests)]
            .into_iter()
            .filter(|(_, secs, allowed)| *secs > STAGE_FACTOR * allowed)
            .map(|(stage, secs, allowed)| {
                Gate::warn(
                    &format!("OVER ALLOWANCE: stage {stage}"),
                    format!(
                        "the {stage} stage ran {secs:.1} s, more than {STAGE_FACTOR} times its allowance of {allowed:.0} s on {os}"
                    ),
                )
            })
            .collect()
    }

    /// The report line of the tests that run in the nightly tier only, and so did not run in
    /// this release-tier run; none when there are none.
    pub fn nightly_note(&self) -> Option<String> {
        let total: usize = self.nightly_only.values().sum();
        (total > 0).then(|| {
            let each: Vec<String> = self
                .nightly_only
                .iter()
                .map(|(k, n)| format!("{k} {n}"))
                .collect();
            format!(
                "{total} tests run in the nightly tier only and did not run here (gate-allowances.json): {}",
                each.join(", ")
            )
        })
    }

    /// The failed rows of the binaries whose nightly-only test count in `found` (binary key to
    /// the count its `--list` gives) is not the count of the allowances file.
    pub fn check_nightly(&self, found: &BTreeMap<String, usize>) -> Vec<Gate> {
        let keys: BTreeSet<&String> = found
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(k, _)| k)
            .chain(self.nightly_only.keys())
            .collect();
        keys.into_iter()
            .filter_map(|k| {
                let listed = found.get(k).copied().unwrap_or(0);
                let filed = self.nightly_only.get(k).copied().unwrap_or(0);
                (listed != filed).then(|| {
                    Gate::ran(
                        &format!("NIGHTLY COUNT: {k}"),
                        false,
                        format!(
                            "{k} lists {listed} nightly-only tests; gate-allowances.json says {filed}"
                        ),
                    )
                })
            })
            .collect()
    }

    /// The allowance of the binary `key` on `os`, in seconds; zero when `os` has no list or the
    /// list has no `key`.
    pub fn allowance(&self, os: &str, key: &str) -> f64 {
        self.platforms
            .get(os)
            .and_then(|l| l.get(key))
            .copied()
            .unwrap_or(0.0)
    }

    /// The binary keys of the platform tier `name` (the `<name>` list of `platforms`), or why
    /// there is none.
    pub fn platform_tier(&self, name: &str) -> Result<BTreeSet<String>, String> {
        self.platforms
            .get(name)
            .map(|l| l.keys().cloned().collect())
            .ok_or_else(|| format!("gate-allowances.json has no `{name}` list: no {name} tier"))
    }

    /// The keys of the workspace's test binaries, rdy-qa's aside, that the tier of `keys` leaves
    /// to the nightly run. The `macos` list names every binary of a whole-workspace build, so it
    /// also names the ones a tier does not build.
    pub fn workspace_outside_tier(&self, keys: &BTreeSet<String>) -> Vec<String> {
        self.platforms
            .get("macos")
            .into_iter()
            .flat_map(|list| list.keys())
            .filter(|k| !k.starts_with("rdy-qa/") && !keys.contains(*k))
            .cloned()
            .collect()
    }

    /// The rdy-qa area binaries of `files` that the tier of `keys` runs, and the keys of the
    /// ones it leaves to the nightly run. With no tier, every area runs.
    pub fn split_tier_areas(
        files: &[String],
        keys: Option<&BTreeSet<String>>,
    ) -> (Vec<String>, Vec<String>) {
        let mut kept = vec![];
        let mut outside = vec![];
        for f in files {
            let key = format!("rdy-qa/test/{f}");
            if keys.is_none_or(|k| k.contains(&key)) {
                kept.push(f.clone());
            } else {
                outside.push(key);
            }
        }
        (kept, outside)
    }

    /// The rows of the binaries in `times` (key, seconds): a warning for one that ran more than
    /// [`ALLOWANCE_FACTOR`] times its allowance on `os`, a failure for one past [`HANG_FACTOR`]
    /// times it (a hang) or with none; and a note when `os` has no list, so nothing was checked.
    pub fn check(&self, os: &str, times: &[(String, f64)]) -> (Vec<Gate>, Option<String>) {
        let Some(list) = self.platforms.get(os) else {
            return (
                vec![],
                Some(format!(
                    "gate-allowances.json has no `{os}` list: the binary times were not checked"
                )),
            );
        };
        let mut rows = vec![];
        for (key, secs) in times {
            match list.get(key) {
                None => rows.push(Gate::ran(
                    &format!("NO ALLOWANCE: {key}"),
                    false,
                    format!("{key} ran {secs:.1} s and has no allowance on {os}"),
                )),
                Some(a) if *secs > hang_limit(*a) => rows.push(Gate::ran(
                    &format!("OVER ALLOWANCE: {key}"),
                    false,
                    format!(
                        "{key} ran {secs:.1} s, past its hang limit of {:.0} s ({HANG_FACTOR} times its allowance of {a:.0} s on {os}, at least {HANG_FLOOR_SECS:.0} s over it): a hang", hang_limit(*a)
                    ),
                )),
                Some(a) if *secs > ALLOWANCE_FACTOR * a => rows.push(Gate::warn(
                    &format!("OVER ALLOWANCE: {key}"),
                    format!(
                        "{key} ran {secs:.1} s, more than {ALLOWANCE_FACTOR} times its allowance of {a:.0} s on {os}: make it faster or move tests to the nightly tier"
                    ),
                )),
                Some(_) => {}
            }
        }
        (rows, None)
    }
}

/// The report line of a child that passed its deadline.
pub fn deadline_line(stage: &str, deadline: Duration) -> String {
    let secs = deadline.as_secs_f64();
    let text = if secs.fract() == 0.0 {
        format!("{}s", deadline.as_secs())
    } else {
        format!("{secs:.1}s")
    };
    format!("deadline {text} passed in stage {stage}")
}

/// The most bytes the gate keeps of one stream of one child. The tail is kept, because a test
/// run ends with its `test result:` lines.
pub const MAX_CHILD_BYTES: usize = 32 * 1024 * 1024;

/// What a child process did. The two streams stay apart, so a line keeps the stream it came from.
#[derive(Clone, Debug, Default)]
pub struct ChildOutput {
    pub ok: bool,
    /// The exit code; none when the process did not start or a signal ended it.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// The bytes dropped from the front of the two streams, over `MAX_CHILD_BYTES`.
    pub dropped: usize,
    /// The child passed its deadline and was ended.
    pub timed_out: bool,
}

impl ChildOutput {
    /// `stdout`, then `stderr`: the text the report parser reads.
    pub fn combined(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }

    /// The exit status as the report shows it.
    pub fn status_text(&self) -> String {
        match (self.ok, self.code) {
            (_, Some(c)) => format!("exit {c}"),
            (true, None) => "exit 0".into(),
            (false, None) => "no exit code".into(),
        }
    }
}

/// Reads `r` to its end and keeps the last `cap` bytes; returns them and the count dropped. It
/// keeps reading after the cap, so the child never blocks on a full pipe.
pub fn read_tail(mut r: impl Read, cap: usize) -> (Vec<u8>, usize) {
    let mut buf: Vec<u8> = Vec::new();
    let mut dropped = 0;
    let mut chunk = [0u8; 65536];
    loop {
        match crate::http::read_retry(&mut r, &mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > cap.saturating_mul(2) {
                    let cut = buf.len() - cap;
                    buf.drain(..cut);
                    dropped += cut;
                }
            }
        }
    }
    if buf.len() > cap {
        let cut = buf.len() - cap;
        buf.drain(..cut);
        dropped += cut;
    }
    (buf, dropped)
}

/// Runs `cmd` with both streams captured and bounded, and no deadline. A process that does not
/// start is a failed child whose `stderr` says why.
pub fn run_bounded(cmd: Command) -> ChildOutput {
    run_child(cmd, None, KILL_GRACE)
}

/// Runs `cmd` for the stage `stage` as [`run_bounded`] does, under `deadline`. Past it, the
/// child's process group gets TERM, then KILL after [`KILL_GRACE`]; the result is a failure whose
/// last `stderr` line is [`deadline_line`], which is also printed.
pub fn run_stage(stage: &str, cmd: Command, deadline: Duration) -> ChildOutput {
    let mut out = run_child(cmd, Some(deadline), KILL_GRACE);
    if out.timed_out {
        let line = deadline_line(stage, deadline);
        eprintln!("{line}");
        if !out.stderr.is_empty() && !out.stderr.ends_with('\n') {
            out.stderr.push('\n');
        }
        out.stderr.push_str(&line);
        out.stderr.push('\n');
    }
    out
}

/// What the workers of one child run report.
enum ChildEvent {
    Stdout((Vec<u8>, usize)),
    Stderr((Vec<u8>, usize)),
    Exited(std::io::Result<ExitStatus>),
}

/// The bounded runner: the child starts in a process group of its own (a Job Object on
/// Windows), so a stop reaches what it started and nothing else. With a deadline, the whole run
/// (exit and both streams) must end by then; past it the group is stopped ([`ProcessGroup::stop`]:
/// TERM, `grace`, KILL) and the workers get `grace` more to finish. A stream whose worker does
/// not finish (a process outside the group holds it) is left empty.
fn run_child(mut cmd: Command, deadline: Option<Duration>, grace: Duration) -> ChildOutput {
    let failed = |e: std::io::Error| ChildOutput {
        stderr: format!("could not run: {e}"),
        ..ChildOutput::default()
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let group = match ProcessGroup::new() {
        Ok(g) => g,
        Err(e) => return failed(e),
    };
    let mut child = match group.spawn(&mut cmd) {
        Ok(c) => c,
        Err(e) => return failed(e),
    };
    let out = child.stdout.take().expect("piped stdout");
    let err = child.stderr.take().expect("piped stderr");
    let (tx, rx) = mpsc::channel();
    let workers = [
        {
            let tx = tx.clone();
            std::thread::Builder::new().spawn(move || {
                let _ = tx.send(ChildEvent::Stdout(read_tail(out, MAX_CHILD_BYTES)));
            })
        },
        {
            let tx = tx.clone();
            std::thread::Builder::new().spawn(move || {
                let _ = tx.send(ChildEvent::Stderr(read_tail(err, MAX_CHILD_BYTES)));
            })
        },
        std::thread::Builder::new().spawn(move || {
            let _ = tx.send(ChildEvent::Exited(child.wait()));
        }),
    ];
    let expected = workers.iter().filter(|w| w.is_ok()).count();
    if let Some(Err(e)) = workers.into_iter().find(|w| w.is_err()) {
        let _ = group.kill();
        return failed(e);
    }
    let until = deadline.and_then(|d| Instant::now().checked_add(d));
    let mut stdout = (Vec::new(), 0);
    let mut stderr = (Vec::new(), 0);
    let mut status = None;
    let mut timed_out = false;
    let mut received = 0;
    while received < expected {
        let event = match (until, timed_out) {
            (Some(at), false) => {
                match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(e) => e,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        timed_out = true;
                        let _ = group.stop(grace);
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            (_, true) => match rx.recv_timeout(grace) {
                Ok(e) => e,
                Err(_) => break,
            },
            (None, false) => match rx.recv() {
                Ok(e) => e,
                Err(_) => break,
            },
        };
        received += 1;
        match event {
            ChildEvent::Stdout(o) => stdout = o,
            ChildEvent::Stderr(e) => stderr = e,
            ChildEvent::Exited(s) => status = Some(s),
        }
    }
    let status = status.and_then(Result::ok);
    ChildOutput {
        ok: !timed_out && status.is_some_and(|s| s.success()),
        code: status.and_then(|s| s.code()),
        stdout: String::from_utf8_lossy(&stdout.0).into_owned(),
        stderr: String::from_utf8_lossy(&stderr.0).into_owned(),
        dropped: stdout.1 + stderr.1,
        timed_out,
    }
}

/// The name of the gate's executable after it steps aside: `qa-gate.running-<pid>.exe`.
pub fn aside_name(pid: u32) -> String {
    format!("qa-gate.running-{pid}.exe")
}

/// Whether `name` is an executable that an earlier gate moved aside.
pub fn is_aside_name(name: &str) -> bool {
    name.strip_prefix("qa-gate.running-")
        .and_then(|r| r.strip_suffix(".exe"))
        .is_some_and(|pid| !pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit()))
}

/// Moves the running gate out of Cargo's way. Windows cannot delete a running executable, and the
/// test builds relink `target/release/qa-gate.exe`, so they would all fail with "Access is
/// denied". It can rename one, so the gate renames itself and Cargo writes a new file. The old
/// files of earlier gates are removed when they are no longer running. Other systems replace a
/// running file without trouble and need none of this.
pub fn step_aside() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().expect("an executable has a directory");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if is_aside_name(&e.file_name().to_string_lossy()) {
                // fails while that gate still runs; it is removed by a later gate
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    std::fs::rename(&exe, dir.join(aside_name(std::process::id())))
}

/// One test executable that Cargo built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestExe {
    /// The test target's name: the directory of `tests/<name>/main.rs`.
    pub name: String,
    pub path: PathBuf,
}

/// The Cargo selection of a platform tier whose binary keys (`<package>/<kind>/<name>`) are
/// `keys`: the packages of the keys, their libraries and binaries, and the test targets the keys
/// name. A `--test <name>` selects that name in every selected package, and a selected package's
/// library and binary unit tests are built whether or not the tier lists them.
pub fn tier_build_args(keys: &BTreeSet<String>) -> Vec<String> {
    let mut packages = BTreeSet::new();
    let mut tests = BTreeSet::new();
    for key in keys {
        let mut parts = key.splitn(3, '/');
        let package = parts.next().unwrap_or_default();
        packages.insert(package);
        if let (Some("test"), Some(name)) = (parts.next(), parts.next()) {
            tests.insert(name);
        }
    }
    let mut args = vec![];
    for package in packages {
        args.extend(["-p", package].map(String::from));
    }
    args.extend(["--lib", "--bins"].map(String::from));
    for name in tests {
        args.extend(["--test", name].map(String::from));
    }
    args
}

/// The gate's one build, which the fresh check runs again: every test of the workspace, rdy-qa's
/// included ([`report::WORKSPACE_TEST_ARGS`]), or, with the binary keys of a platform tier, the
/// tier's selection ([`tier_build_args`]) with the same other arguments. It prints one JSON
/// record per artifact.
pub fn discover_command(tier: Option<&BTreeSet<String>>) -> Command {
    let mut c = match tier {
        None => cargo(&report::WORKSPACE_TEST_ARGS),
        Some(keys) => {
            let selection = tier_build_args(keys);
            let mut args = vec!["test"];
            args.extend(selection.iter().map(String::as_str));
            // after `test --workspace`
            args.extend(&report::WORKSPACE_TEST_ARGS[2..]);
            cargo(&args)
        }
    };
    c.args(tier_feature_args());
    c
}

/// The Cargo feature of the nightly tier's tests. A test moves to the nightly tier by moving into
/// a module `nightly` of its file, behind `#[cfg(feature = "nightly-tests")]`; every workspace
/// crate has the empty feature. The release tier builds without it, so it neither compiles nor
/// runs those tests.
pub const NIGHTLY_FEATURE: &str = "nightly-tests";

/// Whether this run is the nightly tier ([`set_nightly_tier`]).
static NIGHTLY_TIER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Makes every Cargo call of the gate's build (the build, the fresh check, the env probe) enable
/// [`NIGHTLY_FEATURE`] on every workspace crate.
pub fn set_nightly_tier() {
    NIGHTLY_TIER.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// The Cargo arguments of the run's tier: `--features nightly-tests` in the nightly tier, none
/// in the release tier. The gate knows its tier from [`set_nightly_tier`]; a test binary of the
/// gate's build knows it from the feature it was built with. A test's Cargo call without the
/// feature in a nightly run builds a second variant of the workspace's units into the same
/// target directory, and on Windows (MSVC), where an executable's file name has no hash, that
/// variant replaces the gate build's executables, so the fresh check finds them stale.
pub fn tier_feature_args() -> Vec<&'static str> {
    feature_args_for(
        NIGHTLY_TIER.load(std::sync::atomic::Ordering::SeqCst) || cfg!(feature = "nightly-tests"),
    )
}

/// The Cargo arguments of the nightly tier (`nightly`) or the release tier.
pub fn feature_args_for(nightly: bool) -> Vec<&'static str> {
    if nightly {
        vec!["--features", NIGHTLY_FEATURE]
    } else {
        vec![]
    }
}

/// Whether a `--list` line names a test of the nightly tier: a test under a module `nightly`.
pub fn is_nightly_test(list_line: &str) -> bool {
    list_line
        .trim()
        .strip_suffix(": test")
        .is_some_and(|name| name.split("::").any(|seg| seg == "nightly"))
}

/// The count of nightly-tier tests in one binary's `--list` output.
pub fn nightly_count(list_stdout: &str) -> usize {
    list_stdout.lines().filter(|l| is_nightly_test(l)).count()
}

/// The integration-test executables in Cargo's `--message-format=json` output, by target name.
/// A line that is not a record, a unit-test binary and a library are not listed.
pub fn parse_artifacts(json_lines: &str) -> Vec<TestExe> {
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    for line in json_lines.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if v["reason"] != "compiler-artifact" || v["profile"]["test"] != true {
            continue;
        }
        let is_test = v["target"]["kind"]
            .as_array()
            .is_some_and(|k| k.iter().any(|k| k == "test"));
        if let (true, Some(name), Some(path)) = (
            is_test,
            v["target"]["name"].as_str(),
            v["executable"].as_str(),
        ) {
            found.insert(name.to_string(), PathBuf::from(path));
        }
    }
    found
        .into_iter()
        .map(|(name, path)| TestExe { name, path })
        .collect()
}

/// The test executables of a finished discovery, or why there are none: a non-zero exit of Cargo
/// is an error that names its status and its last error lines.
pub fn discovered(out: &ChildOutput) -> Result<Vec<TestExe>, String> {
    if !out.ok {
        return Err(format!(
            "cargo test --no-run exited with {}: {}",
            out.status_text(),
            report::tail(&out.stderr, 5)
        ));
    }
    Ok(parse_artifacts(&out.stdout))
}

/// The command that lists the tests of one executable. The program is the executable itself.
pub fn list_command(exe: &Path, dir: &Path) -> Command {
    let mut c = Command::new(exe);
    c.arg("--list").current_dir(dir);
    c
}

/// The guarded defect ids of every listed executable, and one line for each executable whose
/// listing failed (its name and exit status), in the order of `exes`. The listings run at once,
/// [`BINARY_JOBS`] at a time, on the [`run_areas`] pool: one `--list` start costs about 3 s on
/// Windows, and there is one per test binary.
pub fn list_guarded(
    exes: &[TestExe],
    dir: &Path,
    run: impl Fn(Command) -> ChildOutput + Sync,
) -> (BTreeMap<String, BTreeSet<String>>, Vec<String>) {
    let outs = run_areas(
        exes,
        |_| false,
        BINARY_JOBS,
        |exe| run(list_command(&exe.path, dir)),
    );
    let mut guarded = BTreeMap::new();
    let mut problems = vec![];
    for (exe, out) in exes.iter().zip(outs) {
        if out.ok {
            report::add_guarded_listing(&mut guarded, &exe.name, &out.stdout);
        } else {
            problems.push(format!(
                "`{}` listing exited with {}: {}",
                exe.name,
                out.status_text(),
                report::tail(&out.combined(), 5)
            ));
        }
    }
    (guarded, problems)
}

/// What [`list_guarded`] gives: the guarded ids of each binary, and the problem lines.
pub type GuardedIds = (BTreeMap<String, BTreeSet<String>>, Vec<String>);

/// A [`list_guarded`] run on its own thread, started by [`start_guarded_listing`].
pub struct GuardedListing {
    thread: std::thread::JoinHandle<GuardedIds>,
    /// The text of the first listing child that panicked. The pool's own panic says only that a
    /// worker panicked.
    first_panic: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

/// Starts [`list_guarded`] on one thread and returns at once, so the listing runs beside other
/// work: it needs only the built executables, not any test result.
pub fn start_guarded_listing(
    exes: Vec<TestExe>,
    dir: PathBuf,
    run: impl Fn(Command) -> ChildOutput + Send + Sync + 'static,
) -> GuardedListing {
    let first_panic = std::sync::Arc::new(std::sync::Mutex::new(None));
    let seen = std::sync::Arc::clone(&first_panic);
    let run = move |c: Command| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(c))).unwrap_or_else(|p| {
            if let Ok(mut first) = seen.lock() {
                first.get_or_insert_with(|| panic_text(p.as_ref()));
            }
            std::panic::resume_unwind(p)
        })
    };
    GuardedListing {
        thread: std::thread::spawn(move || list_guarded(&exes, &dir, run)),
        first_panic,
    }
}

impl GuardedListing {
    /// Waits for the listing. A listing that panicked gives no ids and one problem line,
    /// `guarded-id listing stopped: <panic text>`.
    pub fn finish(self) -> GuardedIds {
        self.thread.join().unwrap_or_else(|p| {
            let text = self
                .first_panic
                .lock()
                .ok()
                .and_then(|first| first.clone())
                .unwrap_or_else(|| panic_text(p.as_ref()));
            (
                BTreeMap::new(),
                vec![format!("guarded-id listing stopped: {text}")],
            )
        })
    }
}

/// The guarded ids of a run's listing and the report notes of its failed listings: one
/// `guarded-id listing failed: <problem>` note for each problem line of [`GuardedListing::finish`].
/// With no listing, no ids and no notes.
pub fn finish_guarded_listing(
    listing: Option<GuardedListing>,
) -> (BTreeMap<String, BTreeSet<String>>, Vec<String>) {
    match listing {
        Some(listing) => {
            let (guarded, problems) = listing.finish();
            let notes = problems
                .into_iter()
                .map(|p| format!("guarded-id listing failed: {p}"))
                .collect();
            (guarded, notes)
        }
        None => (BTreeMap::new(), vec![]),
    }
}

/// The message of a panic payload.
fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic without text".to_string())
}

/// The variables that point a test child's temporary files at `root`: `TMPDIR` (Unix) or `TEMP`
/// and `TMP` (Windows), and [`crate::platform::SHORT_TMP_VAR`], which moves the short root of the
/// daemon and swarm tests too.
pub fn tmp_root_vars(root: &Path) -> Vec<(&'static str, PathBuf)> {
    let names: &[&str] = if cfg!(windows) {
        &["TEMP", "TMP"]
    } else {
        &["TMPDIR"]
    };
    names
        .iter()
        .chain([&crate::platform::SHORT_TMP_VAR])
        .map(|n| (*n, root.to_path_buf()))
        .collect()
}

/// The checked `--tmp-root` of the gate: the directory itself, or why the gate refuses it.
pub fn check_tmp_root(dir: &Path) -> Result<PathBuf, String> {
    if !dir.is_dir() {
        return Err(format!(
            "--tmp-root {}: the directory does not exist",
            dir.display()
        ));
    }
    let canonical = dir
        .canonicalize()
        .map_err(|e| format!("--tmp-root {}: {e}", dir.display()))?;
    Ok(PathBuf::from(plain_tmp_root(&canonical.to_string_lossy())))
}

/// The temp root as the tests get it: on Windows without the `\\?\` prefix that `canonicalize`
/// adds to a plain drive path. Git for Windows cannot read a configuration file named by a `\\?\`
/// path, and a test that compares a path it built with one rdy shows gets two spellings.
fn plain_tmp_root(text: &str) -> &str {
    rdy_store::pio::plain_drive_path(text)
}

/// The test binaries that keep the real temp directory whatever `--tmp-root` names, as
/// (package, test target): one real-disk pass over the flush path in every run.
pub const REAL_DISK_BINARIES: &[(&str, &str)] = &[("rdy-store", "durability"), ("rdy-qa", "store")];

/// Whether the test target `name` of `package` keeps the real temp directory.
pub fn on_real_disk(package: &str, name: &str) -> bool {
    REAL_DISK_BINARIES
        .iter()
        .any(|(p, n)| *p == package && *n == name)
}

pub fn cargo(args: &[&str]) -> Command {
    let mut c = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    c.args(args);
    for (name, _) in std::env::vars_os() {
        if let Some(name) = name.to_str()
            && is_run_package_var(name)
        {
            c.env_remove(name);
        }
    }
    c
}

/// Whether `name` is a variable that `cargo run` sets for qa-gate's own package (rdy-qa), and
/// that a Cargo call of the gate must not inherit. Build scripts read some of them, ring's
/// `CARGO_PKG_NAME` and `CARGO_MANIFEST_DIR` among them, and Cargo reruns a build script, and
/// rebuilds everything that depends on it, when such a variable differs from the last build:
/// `cargo qa` from the shell and the gate's own build then rebuilt each other's ring, rustls,
/// ureq and rdy-engine on every run.
pub fn is_run_package_var(name: &str) -> bool {
    name.starts_with("CARGO_PKG_")
        || matches!(
            name,
            "CARGO_MANIFEST_DIR"
                | "CARGO_MANIFEST_PATH"
                | "CARGO_MANIFEST_LINKS"
                | "CARGO_CRATE_NAME"
                | "CARGO_BIN_NAME"
                | "CARGO_PRIMARY_PACKAGE"
                | "OUT_DIR"
        )
}

/// The area binaries that run alone: no other binary runs while one of them runs. The list is
/// empty. It was written for a disk that took about 360 flushes a second. On a RAM disk, with
/// `cli`, `daemon`, `mcp` and `swarm` in the pool of four, every test passed and the rdy-qa
/// areas took 233 s on the Mac, against 455 s with those four alone. Put a binary back on the
/// list only when a run with it in the pool fails or is slower.
pub const SERIAL_AREAS: &[&str] = &[];

/// The Cargo profile of the gate's one build (`[profile.gate]` in the root `Cargo.toml`): the
/// release profile at `opt-level = 1`, with debug assertions and overflow checks on.
pub const GATE_PROFILE: &str = "gate";

/// The gate's one build step: the `rdy` binary, every crate's tests and every rdy-qa binary. A
/// platform tier builds only its own selection ([`discover_command`]) under the same row name,
/// which a retry and the budget rows read.
pub const BUILD_STEP: &str = "cargo test --workspace --profile gate --no-run";

/// One test executable of the gate's build: its package, target kind (`lib`, `bin`, `test`) and
/// target name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TestBinary {
    pub package: String,
    pub kind: String,
    pub name: String,
    pub path: PathBuf,
}

impl TestBinary {
    /// `<package>/<kind>/<name>`: unique in a workspace, and the binary's name in the report.
    pub fn key(&self) -> String {
        format!("{}/{}/{}", self.package, self.kind, self.name)
    }
}

/// The package name of a Cargo package id: `path+file:///w/crates/rdy-qa#0.58.0` (the name is
/// the last path segment), `path+file:///w/x#rdy-qa@0.58.0`, or the old `rdy-qa 0.58.0 (...)`.
pub fn package_name(id: &str) -> Option<&str> {
    if !id.contains("://") || id.contains(" (") {
        return id.split_whitespace().next();
    }
    let (path, frag) = id.rsplit_once('#')?;
    match frag.split_once('@') {
        Some((name, _)) => Some(name),
        None => path.rsplit('/').next(),
    }
}

/// Every test executable in Cargo's `--message-format=json` output, sorted by key: the test
/// builds of libraries, binaries and test targets. A line that is not a record is skipped.
pub fn parse_test_binaries(json_lines: &str) -> Vec<TestBinary> {
    let mut found: BTreeSet<TestBinary> = BTreeSet::new();
    for line in json_lines.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if v["reason"] != "compiler-artifact" || v["profile"]["test"] != true {
            continue;
        }
        let (Some(id), Some(kind), Some(name), Some(path)) = (
            v["package_id"].as_str(),
            v["target"]["kind"][0].as_str(),
            v["target"]["name"].as_str(),
            v["executable"].as_str(),
        ) else {
            continue;
        };
        let Some(package) = package_name(id) else {
            continue;
        };
        found.insert(TestBinary {
            package: package.into(),
            kind: kind.into(),
            name: name.into(),
            path: PathBuf::from(path),
        });
    }
    found.into_iter().collect()
}

/// The units that a build compiled instead of finding fresh, from Cargo's JSON output, one
/// `<package> <target>` line each.
pub fn stale_units(json_lines: &str) -> Vec<String> {
    json_lines
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok())
        .filter(|v| v["reason"] == "compiler-artifact" && v["fresh"] == false)
        .map(|v| {
            format!(
                "{} {}",
                v["package_id"]
                    .as_str()
                    .and_then(package_name)
                    .unwrap_or("?"),
                v["target"]["name"].as_str().unwrap_or("?")
            )
        })
        .collect()
}

/// The rendered compiler errors in Cargo's JSON output, then its last plain lines.
pub fn build_errors(output: &str) -> String {
    let mut errors: Vec<String> = output
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok())
        .filter(|v| v["reason"] == "compiler-message" && v["message"]["level"] == "error")
        .filter_map(|v| v["message"]["rendered"].as_str().map(String::from))
        .take(5)
        .collect();
    let plain: String = output
        .lines()
        .filter(|l| !l.trim_start().starts_with('{'))
        .collect::<Vec<_>>()
        .join("\n");
    errors.push(report::tail(&plain, 10));
    errors.join("\n")
}

/// The name of the profile directory of the executable `exe`: a test runs from
/// `target/<profile>/deps/`, a binary from `target/<profile>/`.
pub fn profile_dir_of(exe: &Path) -> Option<String> {
    let dir = exe.parent()?;
    let dir = if dir.file_name().is_some_and(|n| n == "deps") {
        dir.parent()?
    } else {
        dir
    };
    Some(dir.file_name()?.to_string_lossy().into_owned())
}

/// The Cargo arguments that select the profile this process was built in: none for `debug`
/// (Cargo's default), `--release`, or `--profile <name>`. A Cargo call of a test then builds in
/// the profile, and the target directory, of the run that started it.
pub fn own_profile_args() -> Vec<String> {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|e| profile_dir_of(&e))
        .unwrap_or_else(|| "debug".into());
    match dir.as_str() {
        "debug" => vec![],
        "release" => vec!["--release".into()],
        other => vec!["--profile".into(), other.into()],
    }
}

/// Names the directory where the probe runner writes one record per test binary.
pub const RUNNER_PROBE_VAR: &str = "RDY_QA_RUNNER_PROBE";

/// The name of the probe runner, built beside the gate.
pub const RUNNER_PROBE_BIN: &str = "qa-env-probe";

/// Cargo's runner variable for the target `triple`: `CARGO_TARGET_<TRIPLE>_RUNNER`.
pub fn runner_var(triple: &str) -> String {
    format!(
        "CARGO_TARGET_{}_RUNNER",
        triple.to_ascii_uppercase().replace(['-', '.'], "_")
    )
}

/// The host triple in `rustc -vV` output.
pub fn host_of(rustc_vv: &str) -> Option<&str> {
    rustc_vv
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(str::trim)
}

/// The probe runner's record of one test binary: the binary, and [`env_probe_record`]'s
/// working directory and variables.
pub fn runner_record(exe: &str) -> String {
    let mut v: serde_json::Value =
        serde_json::from_str(&env_probe_record()).expect("the env probe record is JSON");
    v["exe"] = exe.into();
    v.to_string()
}

/// The command that runs the test targets of `selection` (Cargo's package and target arguments)
/// once through the probe runner `probe`, which writes each binary's record into `dir`. With the
/// gate build's selection ([`probe_selection`]) it builds nothing new: it runs in the profile
/// this process was built in (the gate profile under `cargo qa`).
pub fn probe_command(probe: &Path, dir: &Path, triple: &str, selection: &[String]) -> Command {
    let mut args = vec!["test".to_string()];
    args.extend_from_slice(selection);
    args.extend(own_profile_args());
    args.extend(["--locked", "--no-fail-fast"].map(String::from));
    args.extend(tier_feature_args().into_iter().map(String::from));
    let mut c = cargo(&args.iter().map(String::as_str).collect::<Vec<_>>());
    c.env(runner_var(triple), probe).env(RUNNER_PROBE_VAR, dir);
    c
}

/// The records in `dir`, by test binary, each without the probe's own two variables.
pub fn read_runner_records(dir: &Path, triple: &str) -> Result<BTreeMap<PathBuf, AreaEnv>, String> {
    let mut envs = BTreeMap::new();
    let entries = std::fs::read_dir(dir).map_err(|e| format!("env probe records: {e}"))?;
    for entry in entries {
        let path = entry.map_err(|e| format!("env probe records: {e}"))?.path();
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("env probe record {}: {e}", path.display()))?;
        let v: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("env probe record {}: {e}", path.display()))?;
        let exe = v["exe"]
            .as_str()
            .ok_or_else(|| format!("env probe record {} names no binary", path.display()))?;
        let mut env = parse_env_probe(&text)?;
        env.vars.remove(RUNNER_PROBE_VAR);
        env.vars.remove(&runner_var(triple));
        envs.insert(PathBuf::from(exe), env);
    }
    if envs.is_empty() {
        return Err("the env probe recorded no test binary".into());
    }
    Ok(envs)
}

/// Asks Cargo for the working directory and environment it gives each test binary of the gate's
/// build: Cargo runs each test target of the build ([`probe_selection`] of `tier`) through the
/// probe runner (built beside this gate), which records them. `run` runs the command (the caller
/// sets the working directory).
pub fn probe_envs(
    tier: Option<&BTreeSet<String>>,
    run: impl FnOnce(Command) -> ChildOutput,
) -> Result<BTreeMap<PathBuf, AreaEnv>, String> {
    probe_selected(&probe_selection(tier), run)
}

/// The target filters of the probe of a run with no tier: every test binary.
pub const PROBE_TARGETS: [&str; 3] = ["--lib", "--bins", "--tests"];

/// The selection of the gate's probe: the whole workspace with [`PROBE_TARGETS`], or the build's
/// own selection of a platform tier ([`tier_build_args`]), whose target filters already name
/// every binary the build made.
pub fn probe_selection(tier: Option<&BTreeSet<String>>) -> Vec<String> {
    match tier {
        None => workspace_selection(&PROBE_TARGETS),
        Some(keys) => tier_build_args(keys),
    }
}

/// The whole workspace, narrowed to Cargo's target filters `targets`.
fn workspace_selection(targets: &[&str]) -> Vec<String> {
    std::iter::once(&"--workspace")
        .chain(targets)
        .map(|a| a.to_string())
        .collect()
}

/// [`probe_envs`] for the workspace's test targets that `targets` selects (Cargo's filters, such
/// as `--test model`). A test that probes while other test binaries run probes only its own
/// target: a probe of every target makes Cargo link each binary of the workspace again, `rdy`
/// too, and a test that starts `rdy` at that moment finds no file.
pub fn probe_envs_of(
    targets: &[&str],
    run: impl FnOnce(Command) -> ChildOutput,
) -> Result<BTreeMap<PathBuf, AreaEnv>, String> {
    probe_selected(&workspace_selection(targets), run)
}

/// Runs [`probe_command`] of `selection` and reads what the probe runner recorded.
fn probe_selected(
    selection: &[String],
    run: impl FnOnce(Command) -> ChildOutput,
) -> Result<BTreeMap<PathBuf, AreaEnv>, String> {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let vv = Command::new(rustc)
        .arg("-vV")
        .output()
        .map_err(|e| format!("rustc -vV: {e}"))?;
    let vv = String::from_utf8_lossy(&vv.stdout).into_owned();
    let triple = host_of(&vv).ok_or("rustc -vV names no host")?.to_string();
    let exe = std::env::current_exe().map_err(|e| format!("the gate's own path: {e}"))?;
    // the profile directory: the gate's own, or a test's (`target/<profile>/deps/`)
    let mut dir = exe.parent().ok_or("the gate has no directory")?;
    if dir.file_name().is_some_and(|n| n == "deps") {
        dir = dir.parent().ok_or("the test has no profile directory")?;
    }
    let probe = dir.join(format!(
        "{RUNNER_PROBE_BIN}{}",
        std::env::consts::EXE_SUFFIX
    ));
    if !probe.is_file() {
        return Err(format!("the probe runner {} is missing", probe.display()));
    }
    let dir = tempfile::tempdir().map_err(|e| format!("env probe: {e}"))?;
    let out = run(probe_command(&probe, dir.path(), &triple, selection));
    if !out.ok {
        return Err(format!(
            "the env probe exited with {}: {}",
            out.status_text(),
            report::tail(&out.combined(), 5)
        ));
    }
    read_runner_records(dir.path(), &triple)
}

/// How many test binaries run at once. Each binary already runs its tests on every thread.
pub const BINARY_JOBS: usize = 6;

/// How many heavy test binaries (rdy-qa area binaries) of the pool run at once. On Windows it is
/// [`WINDOWS_HEAVY_JOBS`]. Elsewhere it is [`BINARY_JOBS`]: no cap.
pub const HEAVY_JOBS: usize = if cfg!(windows) {
    WINDOWS_HEAVY_JOBS
} else {
    BINARY_JOBS
};

/// The Windows arm of [`HEAVY_JOBS`]: 3. Each area binary runs its tests on every thread of the
/// gate machine and starts rdy processes, so one alone keeps the machine busy. On the earlier
/// 16-thread gate machine, alone, cli took 95 s, io 137 s and release 43 s; with three or four
/// areas at once they took 494 s, 624 s and 292 s, the light binaries beside them two to three
/// times their time, and daemons missed their 30 s start. The cli and io areas are two binaries
/// each now (`cli` + `cli_extra`, `io` + `io_more`), so ten heavy binaries share these lanes.
/// Capacity runs on the current 12-thread, 32 GiB gate machine, one at each cap on the same
/// tree (2,124 passed, 0 failed, 31 ignored, 0 skipped each time, no daemon start missed):
/// 2 at once, pool 487 s and job 1,055 s; 3 at once, pool 444 s and job 1,004 s; 4 at once,
/// pool 478 s and job 1,056 s. Memory stayed under 11 GiB at its peak each time. 3 is the
/// fastest.
pub const WINDOWS_HEAVY_JOBS: usize = 3;

/// How many heavy test binaries run at once when their temporary files are on the real disk
/// (a run with no `--tmp-root`, as the nightly tier runs). Every area writes and flushes its
/// projects there, and six areas at once write faster than the disk takes the data: on the gate
/// Mac a plain `pwrite` of one daemon stalled for whole seconds, daemons missed their 30 s start,
/// and the 5,000-op writes and the 10,000-op port of `mcp2`, `conc1` and `hpr4` (under 5 s
/// alone) got no reply in 60 s. Two at once is the cap that Windows already has for the same
/// reason.
pub const REAL_DISK_HEAVY_JOBS: usize = 2;

/// The cap on heavy binaries of a run: [`REAL_DISK_HEAVY_JOBS`] when the tests' temporary files
/// are on the real disk (`on_tmp_root` false), else [`HEAVY_JOBS`].
pub fn heavy_jobs(on_tmp_root: bool) -> usize {
    if on_tmp_root {
        HEAVY_JOBS
    } else {
        HEAVY_JOBS.min(REAL_DISK_HEAVY_JOBS)
    }
}

/// Whether the test binary `name` of `package` (a target of `kind`) is heavy for
/// [`HEAVY_JOBS`]: an rdy-qa area binary.
pub fn is_heavy(package: &str, kind: &str, _name: &str) -> bool {
    package == "rdy-qa" && kind == "test"
}

/// The variable that sets the test threads of each heavy rdy-qa area binary.
pub const HEAVY_TEST_THREADS_VAR: &str = "RDY_GATE_HEAVY_TEST_THREADS";

/// The most test threads [`HEAVY_TEST_THREADS_VAR`] may name.
pub const MAX_HEAVY_TEST_THREADS: usize = 64;

/// The value of [`HEAVY_TEST_THREADS_VAR`]: `None` when it is unset or empty (the binaries start
/// as before), else a whole number of 1 to [`MAX_HEAVY_TEST_THREADS`]. Anything else is refused
/// with a message that names the variable.
pub fn heavy_test_threads(value: Option<&str>) -> Result<Option<usize>, String> {
    let Some(text) = value.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let whole = text.bytes().all(|b| b.is_ascii_digit());
    match text.parse::<usize>() {
        Ok(n) if whole && (1..=MAX_HEAVY_TEST_THREADS).contains(&n) => Ok(Some(n)),
        _ => Err(format!(
            "{HEAVY_TEST_THREADS_VAR} is {text:?}: it must be a whole number from 1 to \
             {MAX_HEAVY_TEST_THREADS}, or unset"
        )),
    }
}

/// The arguments that the gate gives the test binary `name` of `package` (a target of `kind`):
/// `--test-threads <n>` for a heavy binary when `threads` names a number, else none.
pub fn area_test_args(
    package: &str,
    kind: &str,
    name: &str,
    threads: Option<usize>,
) -> Vec<String> {
    match threads {
        Some(n) if is_heavy(package, kind, name) => vec!["--test-threads".into(), n.to_string()],
        _ => vec![],
    }
}

/// Runs `run` on every item. The items for which `alone` is false share up to `jobs` workers;
/// after them, each item for which `alone` is true runs by itself, so it never overlaps another.
/// The results come back in the order of `items`.
pub fn run_areas<T: Sync, R: Send>(
    items: &[T],
    alone: impl Fn(&T) -> bool,
    jobs: usize,
    run: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    run_areas_capped(items, alone, jobs, |_| false, jobs, run)
}

/// [`run_areas`], with at most `cap` of the items for which `heavy` is true running at once.
/// A free worker takes the first item not yet started, in the order of `items`, that is light or
/// fits under the cap; when only heavy items are left and the cap is full, it waits for one to
/// end.
pub fn run_areas_capped<T: Sync, R: Send>(
    items: &[T],
    alone: impl Fn(&T) -> bool,
    jobs: usize,
    heavy: impl Fn(&T) -> bool + Sync,
    cap: usize,
    run: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    use std::sync::{Condvar, Mutex};
    struct Queue {
        waiting: Vec<usize>,
        heavy_running: usize,
    }
    let shared: Vec<usize> = (0..items.len()).filter(|&i| !alone(&items[i])).collect();
    let workers = jobs.max(1).min(shared.len());
    let cap = cap.max(1);
    let queue = Mutex::new(Queue {
        waiting: shared,
        heavy_running: 0,
    });
    let ended = Condvar::new();
    let done: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let (i, is_heavy) = {
                        let mut q = queue.lock().unwrap_or_else(|p| p.into_inner());
                        loop {
                            if q.waiting.is_empty() {
                                return;
                            }
                            let room = q.heavy_running < cap;
                            if let Some(at) =
                                q.waiting.iter().position(|&i| room || !heavy(&items[i]))
                            {
                                let i = q.waiting.remove(at);
                                let h = heavy(&items[i]);
                                if h {
                                    q.heavy_running += 1;
                                }
                                break (i, h);
                            }
                            q = ended.wait(q).unwrap_or_else(|p| p.into_inner());
                        }
                    };
                    let r = run(&items[i]);
                    done.lock().unwrap_or_else(|p| p.into_inner()).push((i, r));
                    if is_heavy {
                        queue
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .heavy_running -= 1;
                        ended.notify_all();
                    }
                }
            });
        }
    });
    let mut results: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    for (i, r) in done.into_inner().unwrap_or_else(|p| p.into_inner()) {
        results[i] = Some(r);
    }
    for (i, item) in items.iter().enumerate() {
        if alone(item) {
            results[i] = Some(run(item));
        }
    }
    results
        .into_iter()
        .map(|r| r.expect("every item ran"))
        .collect()
}

/// A check that some items of a pool must pass before they run: the release preflight, which
/// the release area needs ([`run_areas_checked`]).
pub struct PoolCheck<'a, T, A, E> {
    /// Whether an item needs the check.
    pub needs: &'a (dyn Fn(&T) -> bool + Sync),
    /// The check: `Ok` lets the items that need it run, `Err` is its refusal.
    pub check: Box<dyn FnOnce() -> Result<A, E> + Send + 'a>,
}

/// [`run_areas_capped`], with an optional [`PoolCheck`]. The check runs on its own thread beside
/// the pool, so the items that do not need it start at once. An item that needs it waits for it
/// on its worker, and runs only when it passed: its result is `None` when the check refused it.
/// The second value is the check's result, `None` with no check. A check that panics refuses
/// every item that needs it, and its panic goes on once the pool has ended.
pub fn run_areas_checked<T: Sync, R: Send, A: Send, E: Send>(
    items: &[T],
    alone: impl Fn(&T) -> bool,
    jobs: usize,
    heavy: impl Fn(&T) -> bool + Sync,
    cap: usize,
    check: Option<PoolCheck<'_, T, A, E>>,
    run: impl Fn(&T) -> R + Sync,
) -> (Vec<Option<R>>, Option<Result<A, E>>) {
    use std::sync::{Condvar, Mutex};
    enum State<A, E> {
        Running,
        Done(Result<A, E>),
        Panicked(Box<dyn std::any::Any + Send>),
    }
    let Some(PoolCheck { needs, check }) = check else {
        let out = run_areas_capped(items, alone, jobs, heavy, cap, run);
        return (out.into_iter().map(Some).collect(), None);
    };
    let state = Mutex::new(State::Running);
    let ended = Condvar::new();
    let out = std::thread::scope(|s| {
        s.spawn(|| {
            let done = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(check)) {
                Ok(result) => State::Done(result),
                Err(p) => State::Panicked(p),
            };
            *state.lock().unwrap_or_else(|p| p.into_inner()) = done;
            ended.notify_all();
        });
        run_areas_capped(items, alone, jobs, heavy, cap, |item| {
            if needs(item) {
                let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
                while matches!(*st, State::Running) {
                    st = ended.wait(st).unwrap_or_else(|p| p.into_inner());
                }
                if !matches!(*st, State::Done(Ok(_))) {
                    return None;
                }
            }
            Some(run(item))
        })
    });
    match state.into_inner().unwrap_or_else(|p| p.into_inner()) {
        State::Done(result) => (out, Some(result)),
        State::Panicked(p) => std::panic::resume_unwind(p),
        State::Running => unreachable!("the check's thread ended with the scope"),
    }
}

/// The working directory and the whole environment that `cargo test` gives an `rdy-qa` test
/// binary. Cargo gives every test target of a package the same ones.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AreaEnv {
    pub cwd: PathBuf,
    pub vars: BTreeMap<String, String>,
}

/// Gives the test binary of `env` an empty person whose home is `home`: every variable that
/// places a home or a config points below it, and there is no agent socket. Tests host servers in
/// their own process, so without this such a server reads the person layer of the account that
/// runs the gate. Cargo's and rustup's homes keep the account's places, which default below the
/// account's home.
pub fn isolate_area_person(env: &mut AreaEnv, home: &Path) {
    let platform = rdy_engine::instructions_config::Platform::HOST;
    let account = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    if let Some(account) = env.vars.get(account).cloned() {
        for (var, dir) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
            env.vars
                .entry(var.to_string())
                .or_insert_with(|| Path::new(&account).join(dir).to_string_lossy().into_owned());
        }
    }
    let vars = crate::instructions::person_env(platform, Some(home), &home.join(".config"));
    for (name, value) in crate::instructions::person_pairs(&vars) {
        match value {
            Some(v) => env
                .vars
                .insert(name.to_string(), v.to_string_lossy().into_owned()),
            None => env.vars.remove(name),
        };
    }
    env.vars.remove("SSH_AUTH_SOCK");
}

/// One area binary run by [`launch_area`].
#[derive(Clone, Debug)]
pub struct AreaRun {
    pub out: ChildOutput,
    pub elapsed: Duration,
}

/// The command that starts the test binary `bin` with `args`, in `env`'s working directory, with
/// `env`'s variables and no others.
pub fn area_command(bin: &Path, env: &AreaEnv, args: &[&str]) -> Command {
    let mut c = Command::new(bin);
    c.args(args)
        .current_dir(&env.cwd)
        .env_clear()
        .envs(&env.vars);
    c
}

/// Starts the test binary `bin` directly, as `cargo test` would ([`area_command`]), for the stage
/// `stage` under `deadline` ([`run_stage`]).
pub fn launch_area(
    bin: &Path,
    env: &AreaEnv,
    args: &[&str],
    stage: &str,
    deadline: Duration,
) -> AreaRun {
    let start = Instant::now();
    let out = run_stage(stage, area_command(bin, env, args), deadline);
    AreaRun {
        out,
        elapsed: start.elapsed(),
    }
}

/// Names the file the env probe test writes its record to.
pub const ENV_PROBE_VAR: &str = "RDY_QA_ENV_PROBE";
/// The area binary that holds the env probe test.
pub const ENV_PROBE_BINARY: &str = "model";
/// The env probe test's full name in [`ENV_PROBE_BINARY`].
pub const ENV_PROBE_TEST: &str = "env_probe::env_probe_dump";

/// The env probe's record of this process: its working directory and every variable, as JSON.
/// A name or value that is not UTF-8 makes it an error record.
pub fn env_probe_record() -> String {
    let record = (|| {
        let cwd = std::env::current_dir().map_err(|e| format!("no working directory: {e}"))?;
        let cwd = cwd
            .to_str()
            .ok_or("the working directory is not UTF-8")?
            .to_string();
        let mut vars = serde_json::Map::new();
        for (k, v) in std::env::vars_os() {
            let (Some(k), Some(v)) = (k.to_str(), v.to_str()) else {
                return Err(format!("the variable {k:?} is not UTF-8"));
            };
            vars.insert(k.to_string(), v.into());
        }
        Ok(serde_json::json!({ "cwd": cwd, "vars": vars }))
    })();
    match record {
        Ok(v) => v.to_string(),
        Err(e) => serde_json::json!({ "error": e }).to_string(),
    }
}

/// The [`AreaEnv`] in an env probe record, without [`ENV_PROBE_VAR`].
pub fn parse_env_probe(text: &str) -> Result<AreaEnv, String> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("env probe record: {e}"))?;
    if let Some(e) = v["error"].as_str() {
        return Err(format!("env probe: {e}"));
    }
    let cwd = v["cwd"].as_str().ok_or("env probe record has no cwd")?;
    let mut vars = BTreeMap::new();
    for (k, val) in v["vars"]
        .as_object()
        .ok_or("env probe record has no vars")?
    {
        let val = val.as_str().ok_or("env probe value is not a string")?;
        vars.insert(k.clone(), val.to_string());
    }
    vars.remove(ENV_PROBE_VAR);
    Ok(AreaEnv {
        cwd: PathBuf::from(cwd),
        vars,
    })
}

/// The `cargo test` arguments that run the env probe test alone, in the profile this process
/// was built in ([`own_profile_args`]). The selection is `--workspace`, as in the gate's build: a
/// selection of rdy-qa alone resolves other features and builds rdy-qa again.
pub fn env_probe_args() -> Vec<String> {
    let mut args: Vec<String> = ["test", "--workspace"].map(String::from).to_vec();
    args.extend(own_profile_args());
    args.extend(tier_feature_args().into_iter().map(String::from));
    args.extend(["--test", ENV_PROBE_BINARY, "--", ENV_PROBE_TEST, "--exact"].map(String::from));
    args
}

pub fn fail_tail(ok: bool, out: &str) -> String {
    if ok {
        String::new()
    } else {
        report::tail(out, 20)
    }
}

/// The prerequisite steps: the locked fetch of every target's crates, then the one build, which
/// needs it.
pub fn prerequisite_steps() -> [GateStep; 2] {
    [
        GateStep::new("cargo fetch --locked", &[], Duration::ZERO),
        GateStep::new(BUILD_STEP, &["cargo fetch --locked"], Duration::ZERO),
    ]
}

/// Runs the prerequisite steps ([`prerequisite_steps`]) through `run` (label, command and
/// deadline in, success and output back), and returns their rows and the build's output (Cargo's
/// JSON artifact records). A failed step is a failed gate row, and its errors go to stderr; a
/// failed fetch skips the build unless `stages` runs every stage. `tier` holds the binary keys
/// of a platform tier, which narrow the build ([`discover_command`]).
pub fn build_steps(
    stages: &mut Stages,
    tier: Option<&BTreeSet<String>>,
    mut run: impl FnMut(&str, Command, Duration) -> (bool, String),
) -> (Vec<Gate>, String) {
    let [fetch, build] = prerequisite_steps();
    let mut gates = Vec::with_capacity(2);
    let mut build_out = String::new();
    for (step, label, cmd) in [
        (
            &fetch,
            "fetch locked dependencies",
            cargo(&["fetch", "--locked"]),
        ),
        (&build, "build", discover_command(tier)),
    ] {
        if let Some(root) = stages.blocked(step) {
            gates.push(stages.skip(step, root));
            continue;
        }
        let (ok, out) = run(label, cmd, step.deadline);
        let detail = if ok {
            String::new()
        } else if step.id == BUILD_STEP {
            build_errors(&out)
        } else {
            report::tail(&out, 20)
        };
        if !ok {
            eprintln!("{detail}");
        }
        stages.record(step, ok);
        gates.push(Gate::ran(&step.id, ok, detail));
        if step.id == BUILD_STEP {
            build_out = out;
        }
    }
    (gates, build_out)
}

/// The gate row of the Python CI tests (`tests/ci`).
pub const PYTHON_CI_GATE: &str = "python ci tests";

/// The `FAIL:` and `ERROR:` lines of `unittest` output, one per failing test, in order.
pub fn python_failures(out: &str) -> Vec<String> {
    out.lines()
        .map(str::trim_end)
        .filter(|l| l.starts_with("FAIL: ") || l.starts_with("ERROR: "))
        .map(String::from)
        .collect()
}

/// Runs the Python CI tests (`python3 -m unittest discover -s tests/ci`, from the repo root)
/// through `run` (label, command and deadline in, success and output back). A missing `python3`
/// or PyYAML is a failed row that says what is missing, never a pass. A failed run lists the
/// failing tests. On Windows the stage does not run (the Linux `policy-tests` job runs these
/// tests) and the error is the report line that says so.
pub fn python_ci_step(
    os: &str,
    mut run: impl FnMut(&str, Command, Duration) -> (bool, String),
) -> Result<Gate, String> {
    if os == "windows" {
        return Err(format!(
            "{PYTHON_CI_GATE}: not run on Windows; the Linux policy-tests job runs the Python CI tests"
        ));
    }
    let fail = |detail: String| Ok(Gate::ran(PYTHON_CI_GATE, false, detail));
    let deadline = UNBOUNDED;
    let mut probe = Command::new("python3");
    probe.args(["-c", "import yaml"]);
    let (ok, out) = run("python3 and PyYAML", probe, deadline);
    if !ok {
        let missing = if out.contains("No module named") {
            "PyYAML is missing (python3 -m pip install -r tests/ci/requirements-release-producers.txt)"
        } else {
            "python3 is missing or does not start"
        };
        eprintln!("{out}");
        return fail(format!(
            "{missing}; the Python CI tests did not run:\n{}",
            report::tail(&out, 5)
        ));
    }
    let mut tests = Command::new("python3");
    tests.args(["-m", "unittest", "discover", "-s", "tests/ci"]);
    // no __pycache__ in the checkout: the report marks a tree with untracked files dirty
    tests.env("PYTHONDONTWRITEBYTECODE", "1");
    let (ok, out) = run("python ci tests", tests, deadline);
    if ok {
        return Ok(Gate::ran(PYTHON_CI_GATE, true, String::new()));
    }
    eprintln!("{out}");
    let failures = python_failures(&out);
    let detail = if failures.is_empty() {
        format!("unittest failed:\n{}", report::tail(&out, 20))
    } else {
        failures.join("\n")
    };
    fail(detail)
}

/// The gate row of the format check. The row keeps the name of the one command it replaced.
pub const FMT_GATE: &str = "cargo fmt --all --check";

/// The names of the workspace members in `cargo metadata --no-deps --format-version 1` output,
/// sorted. Lines that are not the metadata record (a warning on stderr) are skipped.
pub fn workspace_members(out: &str) -> Result<Vec<String>, String> {
    let v = out
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok())
        .find(|v| v["workspace_members"].is_array())
        .ok_or_else(|| "cargo metadata printed no workspace record".to_string())?;
    let ids: BTreeSet<&str> = v["workspace_members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|id| id.as_str())
        .collect();
    let mut names: Vec<String> = v["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["id"].as_str().is_some_and(|id| ids.contains(id)))
        .filter_map(|p| p["name"].as_str().map(String::from))
        .collect();
    names.sort();
    names.dedup();
    if names.is_empty() {
        return Err("cargo metadata listed no workspace members".into());
    }
    Ok(names)
}

/// Checks the format of every workspace member through `run` (label, command and deadline in,
/// success and output back), one `cargo fmt --check -p <member>` each. `cargo fmt --all --check` passes every
/// target root of the workspace to one rustfmt command, and Windows refuses a command line over
/// 32767 characters. Every member is checked; the row fails when the member list cannot be read
/// or any member fails, and its detail names each failing member with the tail of its output.
pub fn fmt_step(mut run: impl FnMut(&str, Command, Duration) -> (bool, String)) -> Gate {
    let fail = |detail: String| Gate::ran(FMT_GATE, false, detail);
    let deadline = UNBOUNDED;
    let (ok, out) = run(
        "workspace members",
        cargo(&["metadata", "--no-deps", "--format-version", "1"]),
        deadline,
    );
    if !ok {
        eprintln!("{out}");
        return fail(format!(
            "cargo metadata failed:\n{}",
            report::tail(&out, 20)
        ));
    }
    let members = match workspace_members(&out) {
        Ok(m) => m,
        Err(e) => return fail(e),
    };
    let mut failed = vec![];
    for member in &members {
        let (ok, out) = run(
            &format!("fmt {member}"),
            cargo(&["fmt", "--check", "-p", member]),
            deadline,
        );
        if !ok {
            eprintln!("{out}");
            failed.push(format!(
                "`cargo fmt --check -p {member}` failed:\n{}",
                report::tail(&out, 20)
            ));
        }
    }
    if failed.is_empty() {
        Gate::ran(FMT_GATE, true, String::new())
    } else {
        fail(failed.join("\n"))
    }
}

/// The id of the locked fetch, the first prerequisite step.
pub const FETCH_STEP: &str = "cargo fetch --locked";

/// The gate row of clippy.
pub const CLIPPY_GATE: &str = "cargo clippy -D warnings";

/// The gate's steps after the prerequisites, and what each needs: the stage plan. The lint steps
/// (the Python CI tests, fmt and clippy) need no build, so they run beside it ([`Lints`]), and no
/// step that runs tests needs them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagePlan {
    pub python: GateStep,
    pub fmt: GateStep,
    pub clippy: GateStep,
    pub env: GateStep,
    pub workspace: GateStep,
    pub discovery: GateStep,
    pub lib: GateStep,
    pub perf: GateStep,
}

impl Default for StagePlan {
    fn default() -> Self {
        Self::new()
    }
}

impl StagePlan {
    pub fn new() -> Self {
        let clippy = GateStep::new(CLIPPY_GATE, &[FETCH_STEP], Duration::ZERO);
        let env = GateStep::new("test environment", &[BUILD_STEP], Duration::ZERO);
        Self {
            python: GateStep::new(PYTHON_CI_GATE, &[], Duration::ZERO),
            fmt: GateStep::new(FMT_GATE, &[], Duration::ZERO),
            workspace: GateStep::new(
                "cargo test --workspace --exclude rdy-qa",
                &[BUILD_STEP, &env.id],
                Duration::ZERO,
            ),
            discovery: GateStep::new("rdy-qa test binaries", &[BUILD_STEP], Duration::ZERO),
            lib: GateStep::new("rdy-qa unit tests", &[BUILD_STEP, &env.id], Duration::ZERO),
            perf: GateStep::new("perf", &[BUILD_STEP], Duration::ZERO),
            clippy,
            env,
        }
    }

    /// The step of the rdy-qa area binary `binary`.
    pub fn area(&self, binary: &str) -> GateStep {
        GateStep::new(
            format!("rdy-qa {binary}"),
            &[&self.discovery.id, &self.env.id],
            Duration::ZERO,
        )
    }

    /// The steps that run test binaries: the workspace's, the discovery of rdy-qa's, the rdy-qa
    /// unit tests, perf and one per area of `areas`.
    pub fn test_steps(&self, areas: &[&str]) -> Vec<GateStep> {
        let mut steps = vec![
            self.env.clone(),
            self.workspace.clone(),
            self.discovery.clone(),
            self.lib.clone(),
            self.perf.clone(),
        ];
        steps.extend(areas.iter().map(|a| self.area(a)));
        steps
    }

    /// The lint steps: the Python CI tests, fmt and clippy.
    pub fn lint_steps(&self) -> [&GateStep; 3] {
        [&self.python, &self.fmt, &self.clippy]
    }
}

/// The command of clippy: every target of the workspace, warnings denied.
pub fn clippy_command() -> Command {
    cargo(&[
        "clippy",
        "--workspace",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ])
}

/// A step's runner: label, command and deadline in, success and output back.
pub trait StepRunner: Fn(&str, Command, Duration) -> (bool, String) + Send + 'static {}
impl<F: Fn(&str, Command, Duration) -> (bool, String) + Send + 'static> StepRunner for F {}

/// The gate's lint steps, each in its own thread: the Python CI tests and fmt beside the build
/// ([`Lints::beside_build`]), clippy beside the test pool ([`Lints::start_clippy`]). The gate
/// waits for them ([`Lints::finish`]) before its fresh check and its report. Their rows are the
/// rows of the steps run alone ([`python_ci_step`], [`fmt_step`]).
#[derive(Default)]
pub struct Lints {
    python: Option<std::thread::JoinHandle<Result<Gate, String>>>,
    fmt: Option<std::thread::JoinHandle<Gate>>,
    clippy: Option<std::thread::JoinHandle<(bool, String)>>,
    clippy_skipped: Option<Gate>,
}

impl Lints {
    /// Starts the Python CI tests of `os` (through `python`) and fmt (through `fmt`), each in its
    /// own thread.
    pub fn beside_build(os: &str, python: impl StepRunner, fmt: impl StepRunner) -> Lints {
        let os = os.to_string();
        Lints {
            python: Some(std::thread::spawn(move || python_ci_step(&os, python))),
            fmt: Some(std::thread::spawn(move || fmt_step(fmt))),
            ..Lints::default()
        }
    }

    /// Starts clippy (through `run`) in its own thread, or keeps its skipped row when `stages`
    /// blocks it.
    pub fn start_clippy(&mut self, plan: &StagePlan, stages: &mut Stages, run: impl StepRunner) {
        match stages.blocked(&plan.clippy) {
            Some(root) => self.clippy_skipped = Some(stages.skip(&plan.clippy, root)),
            None => {
                let deadline = plan.clippy.deadline;
                self.clippy = Some(std::thread::spawn(move || {
                    run("clippy", clippy_command(), deadline)
                }));
            }
        }
    }

    /// Waits for every lint step that started, records clippy's result in `stages`, and returns
    /// the rows (the Python CI tests, fmt, then clippy) and the report lines of the steps that did
    /// not run. A lint thread that panicked is a failed row that names the panic.
    pub fn finish(self, plan: &StagePlan, stages: &mut Stages) -> (Vec<Gate>, Vec<String>) {
        let panicked = |id: &str, p: Box<dyn std::any::Any + Send>| {
            Gate::ran(id, false, format!("the step panicked: {}", panic_text(&*p)))
        };
        let mut rows = vec![];
        let mut notes = vec![];
        if let Some(h) = self.python {
            match h.join() {
                Ok(Ok(g)) => rows.push(g),
                Ok(Err(line)) => {
                    eprintln!("{line}");
                    notes.push(line);
                }
                Err(p) => rows.push(panicked(&plan.python.id, p)),
            }
        }
        if let Some(h) = self.fmt {
            rows.push(h.join().unwrap_or_else(|p| panicked(&plan.fmt.id, p)));
        }
        rows.extend(self.clippy_skipped);
        if let Some(h) = self.clippy {
            let (ok, out) = h
                .join()
                .unwrap_or_else(|p| (false, format!("the step panicked: {}", panic_text(&*p))));
            stages.record(&plan.clippy, ok);
            if !ok {
                eprintln!("{out}");
            }
            rows.push(Gate::ran(&plan.clippy.id, ok, fail_tail(ok, &out)));
        }
        (rows, notes)
    }
}

/// Whether the test binary of `key` (`<package>/<kind>/<name>`) runs on the real disk.
fn key_on_real_disk(key: &str) -> bool {
    let mut parts = key.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(package), Some(_), Some(name)) => on_real_disk(package, name),
        _ => false,
    }
}

/// The start order of the test pool on `os`, as indexes into `keys` (binary keys): the largest
/// allowance first ([`Allowances::allowance`]), so the last one to start is a short one; among
/// equal allowances (none, on a platform with no list), the real-disk binaries, which are slow,
/// then the order of `keys`.
pub fn pool_order(keys: &[String], os: &str, allowances: &Allowances) -> Vec<usize> {
    let mut order: Vec<usize> = (0..keys.len()).collect();
    order.sort_by_key(|&i| !key_on_real_disk(&keys[i]));
    order.sort_by(|&a, &b| {
        allowances
            .allowance(os, &keys[b])
            .total_cmp(&allowances.allowance(os, &keys[a]))
    });
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue180_read_tail_reads_past_an_interrupted_read() {
        let r = crate::http::Script::interrupted(b"first ", b"second");
        assert_eq!(read_tail(r, 1024), (b"first second".to_vec(), 0));
    }

    fn args_of(c: &Command) -> Vec<String> {
        c.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn tgs5_a_run_past_its_target_finishes_and_only_the_ceiling_stops_it() {
        // the ceiling is twice the target unless the run names one
        let start = Instant::now() - Duration::from_secs(30);
        let c = Clock::started(start, Some(Duration::from_secs(20)), None);
        assert_eq!(c.budget_secs(), Some(40));
        assert_eq!(c.target_secs(), Some(20));
        // past the target: the run goes on, with time left before the ceiling
        assert!(!c.spent());
        assert!(c.left() > Duration::from_secs(9) && c.left() <= Duration::from_secs(10));
        let (secs, target) = c.over_target().expect("past the target");
        assert!(secs >= 30.0 && target == 20);
        let slowest = vec![
            ("rdy-qa/test/cli".to_string(), 12.34),
            ("rdy-qa/test/gate".to_string(), 9.0),
        ];
        let row = over_target_row(31.2, 20, &slowest);
        assert_eq!(row.name, OVER_TARGET_ROW);
        assert!(row.pass, "the verdict stays as it is");
        assert_eq!(row.state, report::RowState::Warning);
        assert_eq!(
            row.detail,
            "OVER TARGET: 31 s, target 20 s; slowest binaries: rdy-qa/test/cli 12.3 s, rdy-qa/test/gate 9.0 s"
        );
        assert!(report::overall(&[row], &[], true));
        // an explicit ceiling wins; past it the run is spent and exits 30
        let c = Clock::started(
            start,
            Some(Duration::from_secs(20)),
            Some(Duration::from_secs(25)),
        );
        assert!(c.spent());
        assert_eq!(gate_exit(true, c.spent()), BUDGET_EXIT);
        // inside the target there is no warning
        assert_eq!(
            Clock::new(Some(Duration::from_secs(60)), None).over_target(),
            None
        );
    }

    #[test]
    fn tier1_allowances_hold_stages_and_nightly_counts() {
        let text = r#"{"schema": 1,
            "stages": {"macos": {"build": 250, "tests": 270}, "linux": {"build": 300, "tests": 260}},
            "nightly_only": {"rdy-qa/test/cli": 2},
            "platforms": {"macos": {"rdy-qa/test/cli": 60}, "linux": {"rdy-qa/test/cli": 60},
                          "windows": {"rdy-store/test/durability": 90, "rdy-qa/test/wc": 20}}}"#;
        let a = Allowances::parse(text).unwrap();
        assert_eq!(
            a.stages["macos"],
            StageAllowance {
                build: 250.0,
                tests: 270.0
            }
        );
        // 80 % of the 660 s gate line is 528 s: linux's 560 s is over, and windows has none
        let problems = a.stage_problems();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].starts_with("linux: build 300 s and tests 260 s make 560 s"));
        assert_eq!(problems[1], "windows has no stage allowances");
        // a stage fails past 1.25 times its allowance
        assert!(a.check_stages("macos", 312.0, 337.0).is_empty());
        let rows = a.check_stages("macos", 313.0, 338.0);
        let names: Vec<&str> = rows.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(
            names,
            ["OVER ALLOWANCE: stage build", "OVER ALLOWANCE: stage tests"]
        );
        assert!(
            rows.iter().all(|g| g.pass),
            "a stage over its allowance is a warning"
        );
        assert!(a.check_stages("freebsd", 9e9, 9e9).is_empty());
        // the release report names what the nightly tier holds
        assert_eq!(
            a.nightly_note().unwrap(),
            "2 tests run in the nightly tier only and did not run here (gate-allowances.json): rdy-qa/test/cli 2"
        );
        // the nightly run checks the count each listing gives
        let mut found = BTreeMap::from([("rdy-qa/test/cli".to_string(), 2)]);
        assert!(a.check_nightly(&found).is_empty());
        found.insert("rdy-qa/test/gate".into(), 1);
        found.insert("rdy-qa/test/cli".into(), 1);
        let names: Vec<String> = a
            .check_nightly(&found)
            .into_iter()
            .map(|g| g.name)
            .collect();
        assert_eq!(
            names,
            [
                "NIGHTLY COUNT: rdy-qa/test/cli",
                "NIGHTLY COUNT: rdy-qa/test/gate"
            ]
        );
        // a bad count or stage is an error, not a default
        for bad in [
            r#"{"schema": 1, "platforms": {}, "nightly_only": {"k": 0}}"#,
            r#"{"schema": 1, "platforms": {}, "stages": {"macos": {"build": 1}}}"#,
        ] {
            assert!(Allowances::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn tier2_the_nightly_tier_builds_its_tests_and_the_release_tier_does_not() {
        assert_eq!(feature_args_for(false), Vec::<&str>::new());
        assert_eq!(feature_args_for(true), ["--features", NIGHTLY_FEATURE]);
        assert_eq!(NIGHTLY_FEATURE, "nightly-tests");
        // a test's own Cargo calls build in the tier its binary was built in
        assert_eq!(
            tier_feature_args(),
            feature_args_for(cfg!(feature = "nightly-tests"))
        );
        // every workspace crate declares the feature, so `--features` reaches each one
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for entry in std::fs::read_dir(&root).unwrap() {
            let manifest = entry.unwrap().path().join("Cargo.toml");
            if manifest.is_file() {
                let text = std::fs::read_to_string(&manifest).unwrap();
                assert!(
                    text.contains("\nnightly-tests = []\n"),
                    "{} lacks the nightly-tests feature",
                    manifest.display()
                );
            }
        }
        // a test under a module `nightly` is a nightly-tier test
        let list = "a::nightly::cp11_slow: test\na::cp11_fast: test\nnightly::x: test\nnightly_ish::y: test\nnightly::bench: bench\n";
        assert!(is_nightly_test("cli_plan::nightly::cp11_slow: test"));
        assert!(!is_nightly_test("cli_plan::nightly_ish::y: test"));
        assert_eq!(nightly_count(list), 2);
    }

    #[test]
    fn tier3_a_platform_tier_is_the_list_of_its_name() {
        let a = Allowances::parse(
            r#"{"schema": 1, "platforms": {"windows": {"rdy-qa/test/wc": 20, "rdy-store/lib/rdy_store": 5}}}"#,
        )
        .unwrap();
        let keys = a.platform_tier("windows").unwrap();
        assert_eq!(
            keys.into_iter().collect::<Vec<_>>(),
            ["rdy-qa/test/wc", "rdy-store/lib/rdy_store"]
        );
        assert!(
            a.platform_tier("plan9")
                .unwrap_err()
                .contains("no `plan9` list")
        );
    }

    #[test]
    fn tier7_the_temp_root_is_a_plain_drive_path() {
        assert_eq!(plain_tmp_root(r"\\?\C:\wx\run-tmp"), r"C:\wx\run-tmp");
        assert_eq!(plain_tmp_root(r"\\?\UNC\host\share"), r"\\?\UNC\host\share");
        assert_eq!(plain_tmp_root("/tmp/x"), "/tmp/x");
    }

    #[test]
    fn tier8_a_gate_cargo_call_drops_the_run_package_vars() {
        for v in [
            "CARGO_PKG_NAME",
            "CARGO_PKG_VERSION_MAJOR",
            "CARGO_MANIFEST_DIR",
            "CARGO_MANIFEST_PATH",
            "CARGO_CRATE_NAME",
            "OUT_DIR",
        ] {
            assert!(is_run_package_var(v), "{v}");
        }
        for v in [
            "CARGO",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "CARGO_NET_OFFLINE",
            "CARGO_INCREMENTAL",
            "PATH",
        ] {
            assert!(!is_run_package_var(v), "{v}");
        }
    }

    #[test]
    fn tier9_at_most_cap_heavy_items_run_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // items 0..8 are heavy, 8..14 light: four workers, at most two heavy at a time
        let items: Vec<usize> = (0..14).collect();
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let out = run_areas_capped(
            &items,
            |_| false,
            4,
            |i| *i < 8,
            2,
            |i| {
                if *i < 8 {
                    let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    now.fetch_sub(1, Ordering::SeqCst);
                }
                *i * 10
            },
        );
        assert_eq!(out, (0..14).map(|i| i * 10).collect::<Vec<_>>());
        assert!(most.load(Ordering::SeqCst) <= 2, "never more than the cap");
        // with no cap it is run_areas
        assert_eq!(run_areas(&items, |_| false, 3, |i| *i), items);
        assert!(is_heavy("rdy-qa", "test", "cli"));
        assert!(!is_heavy("rdy-store", "test", "durability"));
        assert!(!is_heavy("rdy-qa", "lib", "rdy_qa"));
        assert!(!is_heavy("rdy-store", "test", "format"));
        const { assert!(HEAVY_JOBS <= BINARY_JOBS) };
        // the real disk takes two heavy binaries at once; a temp root keeps the platform's cap
        assert_eq!(heavy_jobs(false), 2);
        assert_eq!(heavy_jobs(true), HEAVY_JOBS);
    }

    #[test]
    fn tier6_a_platform_tier_runs_only_its_listed_areas() {
        let files: Vec<String> = ["cli", "engine", "engine_read", "wc"]
            .map(String::from)
            .to_vec();
        let keys: BTreeSet<String> = ["rdy-qa/test/wc", "rdy-qa/test/cli", "rdy-store/lib/x"]
            .map(String::from)
            .into();
        let (kept, outside) = Allowances::split_tier_areas(&files, Some(&keys));
        assert_eq!(kept, ["cli", "wc"]);
        assert_eq!(outside, ["rdy-qa/test/engine", "rdy-qa/test/engine_read"]);
        let (kept, outside) = Allowances::split_tier_areas(&files, None);
        assert_eq!(kept, files);
        assert!(outside.is_empty());
    }

    #[test]
    fn plz3_fetch_precedes_build() {
        let mut seen: Vec<(String, Vec<String>)> = vec![];
        let (gates, out) = build_steps(&mut Stages::new(false), None, |label, cmd, _| {
            seen.push((label.to_string(), args_of(&cmd)));
            (true, format!("{label} output"))
        });
        let want: Vec<(String, Vec<String>)> = vec![
            (
                "fetch locked dependencies".into(),
                vec!["fetch".into(), "--locked".into()],
            ),
            (
                "build".into(),
                // a nightly-feature build of this test builds the nightly tier too
                report::WORKSPACE_TEST_ARGS
                    .into_iter()
                    .chain(tier_feature_args())
                    .map(String::from)
                    .collect(),
            ),
        ];
        assert_eq!(seen, want);
        let names: Vec<&str> = gates.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["cargo fetch --locked", BUILD_STEP]);
        assert!(gates.iter().all(|g| g.pass));
        // the build's output comes back for its artifact records
        assert_eq!(out, "build output");
    }

    fn keys_of(keys: &[&str]) -> BTreeSet<String> {
        keys.iter().map(|k| k.to_string()).collect()
    }

    /// The `windows` list of gate-allowances.json, and the file's allowances.
    fn windows_tier() -> (Allowances, BTreeSet<String>) {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("gate-allowances.json");
        let a = Allowances::parse(&std::fs::read_to_string(file).unwrap()).unwrap();
        let keys = a.platform_tier("windows").unwrap();
        (a, keys)
    }

    #[test]
    fn r66020_tier_build_args_select_the_tier() {
        let keys = keys_of(&["b/test/t1", "a/test/t2", "b/bin/b", "a/test/t1", "a/lib/a"]);
        assert_eq!(
            tier_build_args(&keys),
            [
                "-p", "a", "-p", "b", "--lib", "--bins", "--test", "t1", "--test", "t2"
            ]
        );
        // with no tier, the build is today's
        let today: Vec<&str> = report::WORKSPACE_TEST_ARGS
            .into_iter()
            .chain(tier_feature_args())
            .collect();
        let mut built = vec![];
        build_steps(&mut Stages::new(false), None, |label, cmd, _| {
            if label == "build" {
                built = args_of(&cmd);
            }
            (true, String::new())
        });
        assert_eq!(built, today);
        assert_eq!(args_of(&discover_command(None)), today);
    }

    #[test]
    fn r66020_build_probe_and_fresh_check_share_the_selection() {
        let keys = keys_of(&["a/lib/a", "a/test/t1", "b/bin/b", "b/test/t2"]);
        let mut head = vec!["test".to_string()];
        head.extend(tier_build_args(&keys));
        let mut build = vec![];
        build_steps(&mut Stages::new(false), Some(&keys), |label, cmd, _| {
            if label == "build" {
                build = args_of(&cmd);
            }
            (true, String::new())
        });
        let mut want = head.clone();
        want.extend(
            report::WORKSPACE_TEST_ARGS[2..]
                .iter()
                .map(|a| a.to_string()),
        );
        want.extend(tier_feature_args().into_iter().map(String::from));
        assert_eq!(build, want);
        assert_eq!(args_of(&discover_command(Some(&keys))), want);
        let probe = args_of(&probe_command(
            Path::new("probe"),
            Path::new("records"),
            "x86_64-pc-windows-msvc",
            &probe_selection(Some(&keys)),
        ));
        assert_eq!(probe[..head.len()], head[..], "{probe:?}");
        for args in [&build, &probe] {
            assert!(
                !args.iter().any(|a| a == "--tests" || a == "--workspace"),
                "{args:?}"
            );
        }
        // the probe names no target filter beyond the selection's
        let filters = |args: &[String]| args.iter().filter(|a| *a == "--test").count();
        assert_eq!(filters(&probe), filters(&build));
        // with no tier the probe runs every test target, as before
        assert_eq!(
            probe_selection(None),
            ["--workspace", "--lib", "--bins", "--tests"]
        );
    }

    /// The test executables that the Windows tier's selection builds and its list does not run.
    const WINDOWS_TIER_EXTRAS: &[&str] = &[
        "rdy-mcp/lib/rdy_mcp",
        "rdy-qa/bin/qa-env-probe",
        "rdy-qa/bin/qa-follower",
        "rdy-qa/bin/qa-gate",
        "rdy-qa/bin/qa-perf",
        "rdy-qa/bin/qa-release-install",
        "rdy-qa/bin/qa-release-package",
        "rdy-qa/bin/qa-release-readme",
        "rdy-qa/bin/qa-release-sample",
        "rdy-qa/bin/qa-release-sources",
        "rdy-qa/bin/qa-release-trust",
        "rdy-qa/lib/rdy_qa",
    ];

    #[test]
    fn r66020_windows_tier_builds_its_binaries_and_named_extras() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut metadata = cargo(&[
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ]);
        metadata.current_dir(root);
        let out = metadata.output().expect("cargo metadata");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let meta: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let (_, windows) = windows_tier();
        let args = tier_build_args(&windows);
        let values = |flag: &str| -> BTreeSet<&str> {
            args.windows(2)
                .filter(|w| w[0] == flag)
                .map(|w| w[1].as_str())
                .collect()
        };
        let (packages, names) = (values("-p"), values("--test"));
        assert!(args.iter().any(|a| a == "--lib") && args.iter().any(|a| a == "--bins"));
        let mut selected = BTreeSet::new();
        for p in meta["packages"].as_array().unwrap() {
            let package = p["name"].as_str().unwrap();
            if !packages.contains(package) {
                continue;
            }
            for t in p["targets"].as_array().unwrap() {
                let (kind, name) = (t["kind"][0].as_str().unwrap(), t["name"].as_str().unwrap());
                if kind == "lib" || kind == "bin" || (kind == "test" && names.contains(name)) {
                    selected.insert(format!("{package}/{kind}/{name}"));
                }
            }
        }
        let missing: Vec<&String> = windows.difference(&selected).collect();
        assert!(missing.is_empty(), "not built: {missing:?}");
        let extras: Vec<&str> = selected.difference(&windows).map(String::as_str).collect();
        assert_eq!(
            extras, WINDOWS_TIER_EXTRAS,
            "a new test binary in a selected package: add a `windows` key or name it here"
        );
    }

    #[test]
    fn r66020_the_report_names_the_binaries_a_tier_does_not_build() {
        let a = Allowances::parse(
            r#"{"schema": 1, "platforms": {
                "macos": {"a/lib/a": 1, "a/test/t1": 1, "c/test/t3": 1, "rdy-qa/test/cli": 1},
                "windows": {"a/test/t1": 1}}}"#,
        )
        .unwrap();
        // every binary of the whole-workspace list that the tier leaves out, rdy-qa's aside: the
        // gate names those from its plan
        assert_eq!(
            a.workspace_outside_tier(&keys_of(&["a/test/t1"])),
            ["a/lib/a", "c/test/t3"]
        );
        let (a, windows) = windows_tier();
        let outside = a.workspace_outside_tier(&windows);
        assert!(outside.contains(&"rdy-engine/lib/rdy_engine".to_string()));
        assert!(outside.contains(&"rdy-daemon/test/history_fetch".to_string()));
        assert!(
            include_str!("bin/qa-gate.rs").contains("workspace_outside_tier("),
            "the gate's report names them"
        );
    }

    #[test]
    fn plz3_fetch_failure_remains_a_failed_gate() {
        // a failed fetch skips the build, which needs it
        let mut labels: Vec<String> = vec![];
        let (gates, _) = build_steps(&mut Stages::new(false), None, |label, _, _| {
            labels.push(label.to_string());
            (false, "locked fetch failed".to_string())
        });
        assert_eq!(labels, ["fetch locked dependencies"]);
        assert_eq!(gates.len(), 2);
        assert!(!gates[0].pass);
        assert_eq!(gates[0].detail, "locked fetch failed");
        assert!(!gates[1].pass);
        assert_eq!(
            gates[1].state,
            report::RowState::Skipped {
                after: "cargo fetch --locked".into()
            }
        );
        assert!(!report::overall(&gates, &[], true));
        // with every stage, both run
        let mut labels: Vec<String> = vec![];
        let (gates, _) = build_steps(&mut Stages::new(true), None, |label, _, _| {
            labels.push(label.to_string());
            if label == "fetch locked dependencies" {
                (false, "locked fetch failed".to_string())
            } else {
                (true, String::new())
            }
        });
        assert_eq!(labels, ["fetch locked dependencies", "build"]);
        assert!(!gates[0].pass);
        assert!(gates[1].pass);
        assert!(!report::overall(&gates, &[], true));
    }

    #[test]
    fn pci1_python_stage_runs_unittest_from_the_root() {
        let mut seen: Vec<Vec<String>> = vec![];
        let gate = python_ci_step("linux", |_, cmd, _| {
            seen.push(args_of(&cmd));
            (true, String::new())
        })
        .unwrap();
        assert!(gate.pass, "{gate:?}");
        assert_eq!(gate.name, PYTHON_CI_GATE);
        assert_eq!(
            seen.last().unwrap(),
            &["-m", "unittest", "discover", "-s", "tests/ci"].map(String::from)
        );
    }

    #[test]
    fn pci2_failing_python_run_fails_and_names_the_tests() {
        let out = "...F\n======\nFAIL: test_a (test_x.T.test_a)\n---\nERROR: test_b (test_y.U.test_b)\nRan 4 tests\nFAILED (failures=1, errors=1)\n";
        let gate = python_ci_step("linux", |label, _, _| {
            if label == "python ci tests" {
                (false, out.into())
            } else {
                (true, String::new())
            }
        })
        .unwrap();
        assert!(!gate.pass);
        assert_eq!(
            gate.detail,
            "FAIL: test_a (test_x.T.test_a)\nERROR: test_b (test_y.U.test_b)"
        );
        assert!(!report::overall(&[gate], &[], true));
    }

    #[test]
    fn pci3_missing_interpreter_or_pyyaml_fails_not_passes() {
        let mut ran_tests = false;
        let gate = python_ci_step("linux", |label, _, _| {
            ran_tests |= label == "python ci tests";
            (false, "No such file or directory (os error 2)".into())
        })
        .unwrap();
        assert!(!gate.pass && !ran_tests);
        assert!(
            gate.detail.contains("python3 is missing"),
            "{}",
            gate.detail
        );
        let gate = python_ci_step("macos", |_, _, _| {
            (false, "ModuleNotFoundError: No module named 'yaml'".into())
        })
        .unwrap();
        assert!(!gate.pass);
        assert!(gate.detail.contains("PyYAML is missing"), "{}", gate.detail);
    }

    #[test]
    fn pci4_windows_skips_with_a_reason() {
        let skip = python_ci_step("windows", |_, _, _| panic!("must not run")).unwrap_err();
        assert!(skip.contains("not run on Windows"), "{skip}");
    }

    #[test]
    fn tgs2_default_deadlines_are_twice_the_median_with_a_floor() {
        // No median sets a deadline any more: a child's deadline is the time left on the run's
        // one clock, and a run with no budget has no deadline.
        assert_eq!(Clock::new(None, None).left(), UNBOUNDED);
        assert!(!Clock::new(None, None).spent());
        // a child that sleeps past the ceiling is stopped, and the run exits 30 with the row
        let clock = Clock::new(None, Some(Duration::from_secs(1)));
        let t = Instant::now();
        let out = run_stage(
            "rdy-qa swarm",
            crate::platform::fixture_command("hang"),
            clock.left(),
        );
        assert!(out.timed_out, "{}", out.combined());
        assert!(!out.ok);
        assert!(t.elapsed() < Duration::from_secs(1) + KILL_GRACE + Duration::from_secs(5));
        assert!(clock.spent());
        assert_eq!(clock.left(), Duration::ZERO);
        let row = budget_row(clock.budget_secs().expect("a budget"), "rdy-qa swarm");
        assert_eq!(row.name, BUDGET_ROW);
        assert!(!row.pass);
        assert_eq!(row.detail, "BUDGET: 1 s spent in stage rdy-qa swarm");
        assert_eq!(gate_exit(false, clock.spent()), 30);
        assert_eq!(gate_exit(true, true), BUDGET_EXIT);
        assert_eq!(gate_exit(true, false), 0);
        assert_eq!(gate_exit(false, false), 1);
        // a child the spent clock does not start is a timed-out failure that says so
        let skipped = not_started("rdy-qa store");
        assert!(skipped.timed_out && !skipped.ok);
        assert!(
            skipped.stderr.contains("budget is spent"),
            "{}",
            skipped.stderr
        );
        assert_eq!(
            deadline_line("rdy-qa swarm", Duration::from_secs(1)),
            "deadline 1s passed in stage rdy-qa swarm"
        );
    }

    #[test]
    fn r65017_an_unbudgeted_test_binary_has_a_fixed_deadline() {
        assert_eq!(UNBUDGETED_BINARY_DEADLINE, Duration::from_secs(3600));
    }

    #[test]
    fn tgs4_the_clock_covers_the_alias_build() {
        assert_eq!(parse_etime("00:07"), Some(Duration::from_secs(7)));
        assert_eq!(parse_etime(" 01:02 "), Some(Duration::from_secs(62)));
        assert_eq!(parse_etime("02:00:01"), Some(Duration::from_secs(7201)));
        assert_eq!(parse_etime("1-00:00:00"), Some(Duration::from_secs(86_400)));
        assert_eq!(parse_etime("7"), None);
        assert_eq!(parse_etime("a:b"), None);
        // this test process started before this line ran
        #[cfg(unix)]
        assert!(process_elapsed().is_some());
    }

    #[test]
    fn tgs3_a_binary_past_twice_its_allowance_warns_and_past_four_times_fails() {
        let file = r#"{"schema": 1, "platforms": {"macos": {
            "rdy-qa/test/cli": 100, "rdy-qa/test/hung": 100, "rdy-store/test/durability": 50,
            "rdy-engine/test/core": 18}}}"#;
        let allowances = Allowances::parse(file).expect("parse");
        let times = vec![
            ("rdy-qa/test/cli".to_string(), 210.0),
            ("rdy-qa/test/hung".to_string(), 401.0),
            ("rdy-store/test/durability".to_string(), 99.0),
            ("rdy-qa/test/new".to_string(), 1.0),
            // more than four times a short allowance, but under the floor: a warning, not a hang
            ("rdy-engine/test/core".to_string(), 77.9),
        ];
        let (rows, note) = allowances.check("macos", &times);
        assert_eq!(note, None);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "OVER ALLOWANCE: rdy-qa/test/cli",
                "OVER ALLOWANCE: rdy-qa/test/hung",
                "NO ALLOWANCE: rdy-qa/test/new",
                "OVER ALLOWANCE: rdy-engine/test/core"
            ]
        );
        // past twice its allowance a binary is a warning that names it; past four times, a hang
        // that fails
        assert!(rows[0].pass && rows[0].state == report::RowState::Warning);
        assert_eq!(report::gate_result(&rows[0]), "WARN");
        assert!(rows[0].detail.contains("210.0 s"), "{}", rows[0].detail);
        assert!(
            !rows[1].pass && rows[1].detail.ends_with(": a hang"),
            "{}",
            rows[1].detail
        );
        assert!(!rows[2].pass);
        assert!(rows[3].pass && rows[3].state == report::RowState::Warning);
        assert!(
            report::overall(&rows[..1], &[], true),
            "a warning keeps the verdict"
        );
        // a platform with no list checks nothing and says so
        let (rows, note) = allowances.check("linux", &times);
        assert!(rows.is_empty());
        assert!(note.expect("a note").contains("no `linux` list"));
        // a bad file is an error, never an empty list
        assert!(Allowances::parse(r#"{"schema": 2, "platforms": {}}"#).is_err());
        assert!(Allowances::parse(r#"{"schema": 1, "platforms": {"macos": {"a": 0}}}"#).is_err());
        // the file in the crate reads
        let ours = Allowances::parse(include_str!("../gate-allowances.json")).expect("ours");
        assert!(
            ours.platforms
                .values()
                .flat_map(|l| l.values())
                .all(|s| *s > 0.0)
        );
    }

    const METADATA: &str = r#"{"packages":[{"name":"rdy-store","id":"path+file:///w/crates/rdy-store#0.1.0"},{"name":"serde","id":"registry+https://x#serde@1.0.0"},{"name":"rdy-qa","id":"path+file:///w/crates/rdy-qa#0.1.0"}],"workspace_members":["path+file:///w/crates/rdy-store#0.1.0","path+file:///w/crates/rdy-qa#0.1.0"],"workspace_root":"/w"}"#;

    #[test]
    fn wx34_fmt_checks_one_member_at_a_time() {
        // one `cargo fmt --check -p <member>` per workspace member, so no single rustfmt command
        // carries every target root of the workspace (Windows refuses a command line over 32767
        // characters)
        let mut seen: Vec<(String, Vec<String>)> = vec![];
        let gate = fmt_step(|label, cmd, _| {
            seen.push((label.to_string(), args_of(&cmd)));
            if label == "workspace members" {
                (true, format!("{METADATA}\nwarning: a stray line\n"))
            } else {
                (true, String::new())
            }
        });
        let want: Vec<(String, Vec<String>)> = vec![
            (
                "workspace members".into(),
                ["metadata", "--no-deps", "--format-version", "1"]
                    .map(String::from)
                    .to_vec(),
            ),
            (
                "fmt rdy-qa".into(),
                ["fmt", "--check", "-p", "rdy-qa"]
                    .map(String::from)
                    .to_vec(),
            ),
            (
                "fmt rdy-store".into(),
                ["fmt", "--check", "-p", "rdy-store"]
                    .map(String::from)
                    .to_vec(),
            ),
        ];
        assert_eq!(seen, want);
        assert_eq!(gate.name, "cargo fmt --all --check");
        assert!(gate.pass);
        assert_eq!(gate.detail, "");
    }

    #[test]
    fn wx34_fmt_names_each_failing_member_and_checks_the_rest() {
        let mut labels: Vec<String> = vec![];
        let gate = fmt_step(|label, _, _| {
            labels.push(label.to_string());
            match label {
                "workspace members" => (true, METADATA.to_string()),
                "fmt rdy-qa" => (
                    false,
                    "Diff in /w/crates/rdy-qa/src/lib.rs:1:\n".to_string(),
                ),
                _ => (true, String::new()),
            }
        });
        // a failed member does not stop the others
        assert_eq!(labels, ["workspace members", "fmt rdy-qa", "fmt rdy-store"]);
        assert!(!gate.pass);
        assert!(gate.detail.contains("rdy-qa"), "{}", gate.detail);
        assert!(gate.detail.contains("Diff in"), "{}", gate.detail);
        assert!(!gate.detail.contains("rdy-store"), "{}", gate.detail);
    }

    #[test]
    fn wx34_fmt_fails_when_the_members_cannot_be_listed() {
        let mut labels: Vec<String> = vec![];
        let gate = fmt_step(|label, _, _| {
            labels.push(label.to_string());
            (false, "error: could not find Cargo.toml\n".to_string())
        });
        assert_eq!(labels, ["workspace members"]);
        assert!(!gate.pass);
        assert!(gate.detail.contains("could not find"), "{}", gate.detail);
        // an answer with no members is a failure too: the step must check something
        let gate = fmt_step(|_, _, _| (true, "not json\n".to_string()));
        assert!(!gate.pass);
        let empty = r#"{"packages":[],"workspace_members":[]}"#;
        let gate = fmt_step(|_, _, _| (true, empty.to_string()));
        assert!(!gate.pass);
    }

    const ARTIFACTS: &str = r#"{"reason":"compiler-message","message":{}}
not json at all
{"reason":"compiler-artifact","profile":{"test":true},"target":{"kind":["test"],"name":"engine_read"},"executable":"C:\\work\\target\\release\\deps\\engine_read-1a2b.exe"}
{"reason":"compiler-artifact","profile":{"test":true},"target":{"kind":["lib"],"name":"rdy_qa"},"executable":"C:\\work\\target\\release\\deps\\rdy_qa-9.exe"}
{"reason":"compiler-artifact","profile":{"test":true},"target":{"kind":["bin"],"name":"qa-gate"},"executable":"C:\\work\\target\\release\\deps\\qa_gate-3.exe"}
{"reason":"compiler-artifact","profile":{"test":false},"target":{"kind":["test"],"name":"cli"},"executable":null}
{"reason":"compiler-artifact","profile":{"test":true},"target":{"kind":["test"],"name":"cli"},"executable":"C:\\work\\target\\release\\deps\\cli-7.exe"}
{"reason":"compiler-artifact","profile":{"test":true},"target":{"kind":["test"],"name":"cli"},"executable":"C:\\work\\target\\release\\deps\\cli-7.exe"}
{"reason":"build-finished","success":true}
"#;

    fn exe(name: &str) -> TestExe {
        TestExe {
            name: name.into(),
            path: PathBuf::from(format!("/t/{name}")),
        }
    }

    fn done(ok: bool, code: i32, stdout: &str) -> ChildOutput {
        ChildOutput {
            ok,
            code: Some(code),
            stdout: stdout.into(),
            ..ChildOutput::default()
        }
    }

    #[test]
    fn wx33_gate_lists_tests_without_sh() {
        let c = list_command(Path::new("/t/engine_read-1"), Path::new("/w"));
        assert_eq!(c.get_program(), "/t/engine_read-1");
        assert_eq!(args_of(&c), ["--list"]);
        let d = discover_command(None);
        assert_ne!(d.get_program(), "sh");
        let args = args_of(&d);
        assert!(args.contains(&"--no-run".to_string()));
        assert!(args.contains(&"--message-format=json".to_string()));
        assert!(!args.contains(&"-c".to_string()));
        // the gate binary starts no shell
        let gate_src = include_str!("bin/qa-gate.rs");
        assert!(!gate_src.contains("Command::new(\"sh\")"));
        assert!(!gate_src.contains("\"-c\","));
        // structured discovery: tests only, by target name, duplicates once
        let found = parse_artifacts(ARTIFACTS);
        let names: Vec<&str> = found.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["cli", "engine_read"]);
        assert!(
            found[1]
                .path
                .to_string_lossy()
                .ends_with("engine_read-1a2b.exe")
        );
        // a listing keeps its binary name, and a failed child is named with its status
        let seen = std::sync::Mutex::new(vec![]);
        let (guarded, problems) = list_guarded(
            &[exe("engine_read"), exe("daemon"), exe("cli")],
            Path::new("/w"),
            |c| {
                seen.lock()
                    .unwrap()
                    .push(c.get_program().to_string_lossy().into_owned());
                match c.get_program().to_str().unwrap() {
                    "/t/daemon" => done(false, 101, ""),
                    _ => done(true, 0, "m::ord1_a: test\r\nm::plain: test\r\n"),
                }
            },
        );
        // the listings run at once, so only the set of programs is fixed, not their order
        let mut seen = seen.into_inner().unwrap();
        seen.sort();
        assert_eq!(seen, ["/t/cli", "/t/daemon", "/t/engine_read"]);
        assert_eq!(guarded["engine"].iter().collect::<Vec<_>>(), ["ord1"]);
        assert_eq!(guarded["cli"].iter().collect::<Vec<_>>(), ["ord1"]);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("`daemon`") && problems[0].contains("exit 101"));
        // a non-zero cargo is an error naming its status
        let mut bad = done(false, 101, "");
        bad.stderr = "error: could not compile\n".into();
        let e = discovered(&bad).unwrap_err();
        assert!(
            e.contains("exit 101") && e.contains("could not compile"),
            "{e}"
        );
        assert_eq!(discovered(&done(true, 0, ARTIFACTS)).unwrap().len(), 2);
    }

    #[test]
    fn r611_guarded_listings_run_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Condvar, Mutex};
        // Twice as many executables as workers. Each listing waits until BINARY_JOBS listings have
        // started: one at a time, the first never sees the others and the wait gives up.
        let names: Vec<String> = (0..2 * BINARY_JOBS)
            .map(|n| format!("area{n:02}"))
            .collect();
        let exes: Vec<TestExe> = names.iter().map(|n| exe(n)).collect();
        let started = Mutex::new(0usize);
        let all_in = Condvar::new();
        let (now, most, gave_up) = (
            AtomicUsize::new(0),
            AtomicUsize::new(0),
            AtomicUsize::new(0),
        );
        let (guarded, problems) = list_guarded(&exes, Path::new("/w"), |c| {
            let n = now.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(n, Ordering::SeqCst);
            {
                let mut s = started.lock().unwrap();
                *s += 1;
                all_in.notify_all();
                // a guard against a hang, not a timing check: it passes as soon as the others start
                let (_s, wait) = all_in
                    .wait_timeout_while(s, Duration::from_secs(60), |s| *s < BINARY_JOBS)
                    .unwrap();
                if wait.timed_out() {
                    gave_up.fetch_add(1, Ordering::SeqCst);
                }
            }
            now.fetch_sub(1, Ordering::SeqCst);
            let program = c.get_program().to_string_lossy().into_owned();
            assert_eq!(args_of(&c), ["--list"]);
            assert_eq!(c.get_current_dir(), Some(Path::new("/w")));
            // two listings fail; their lines keep the order of the executables
            if program == "/t/area03" || program == "/t/area09" {
                done(false, 101, "")
            } else {
                let id = &program["/t/area".len()..];
                done(true, 0, &format!("m::ord{id}_a: test\nm::plain: test\n"))
            }
        });
        assert_eq!(gave_up.load(Ordering::SeqCst), 0, "a listing waited alone");
        assert_eq!(
            most.load(Ordering::SeqCst),
            BINARY_JOBS,
            "BINARY_JOBS workers"
        );
        assert_eq!(problems.len(), 2);
        assert!(
            problems[0].starts_with("`area03` listing exited with exit 101"),
            "{problems:?}"
        );
        assert!(
            problems[1].starts_with("`area09` listing exited with exit 101"),
            "{problems:?}"
        );
        // every other listing is read, each under its own binary name
        let listed: Vec<(&str, Vec<&str>)> = guarded
            .iter()
            .map(|(k, v)| (k.as_str(), v.iter().map(String::as_str).collect()))
            .collect();
        let want: Vec<(String, Vec<String>)> = names
            .iter()
            .filter(|n| *n != "area03" && *n != "area09")
            .map(|n| (n.clone(), vec![format!("ord{}", &n["area".len()..])]))
            .collect();
        let want: Vec<(&str, Vec<&str>)> = want
            .iter()
            .map(|(k, v)| (k.as_str(), v.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(listed, want);
    }

    #[test]
    fn r6501_guarded_listing_runs_beside_other_work() {
        use std::sync::{Arc, Barrier};
        // The listing's one child waits on a barrier of two, and so does this thread. Run in
        // turn, neither would pass it: the test ends only when both run at once.
        let exes = vec![exe("engine_read"), exe("daemon")];
        let fake = |c: &Command| match c.get_program().to_str().unwrap() {
            "/t/daemon" => done(false, 101, ""),
            _ => done(true, 0, "m::ord1_a: test\nm::plain: test\n"),
        };
        let barrier = Arc::new(Barrier::new(2));
        let waits = Arc::clone(&barrier);
        let listing = start_guarded_listing(exes.clone(), PathBuf::from("/w"), move |c| {
            if c.get_program() == "/t/engine_read" {
                waits.wait();
            }
            fake(&c)
        });
        barrier.wait();
        let got = listing.finish();
        let want = list_guarded(&exes, Path::new("/w"), |c| fake(&c));
        assert_eq!(got, want);
        assert_eq!(got.0["engine"].iter().collect::<Vec<_>>(), ["ord1"]);
        assert_eq!(got.1.len(), 1, "{:?}", got.1);
    }

    #[test]
    fn r6501_a_stopped_listing_is_one_problem_line() {
        let listing = start_guarded_listing(
            vec![exe("engine_read"), exe("cli")],
            PathBuf::from("/w"),
            |_| panic!("the child could not start"),
        );
        let (guarded, problems) = listing.finish();
        assert!(guarded.is_empty(), "{guarded:?}");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("guarded-id listing stopped: "),
            "{problems:?}"
        );
        assert!(
            problems[0].contains("the child could not start"),
            "{problems:?}"
        );
    }

    #[test]
    fn tgb1_the_gate_reads_every_test_binary_of_its_one_build() {
        let json = r#"{"reason":"compiler-artifact","package_id":"path+file:///w/crates/rdy-store#0.58.0","profile":{"test":true},"target":{"kind":["test"],"name":"durability"},"executable":"/t/gate/deps/durability-1","fresh":true}
{"reason":"compiler-artifact","package_id":"path+file:///w/crates/rdy-store#0.58.0","profile":{"test":true},"target":{"kind":["lib"],"name":"rdy_store"},"executable":"/t/gate/deps/rdy_store-2","fresh":false}
{"reason":"compiler-artifact","package_id":"path+file:///w/x#rdy-qa@0.58.0","profile":{"test":true},"target":{"kind":["test"],"name":"cli"},"executable":"/t/gate/deps/cli-3","fresh":true}
{"reason":"compiler-artifact","package_id":"path+file:///w/crates/rdy-cli#0.58.0","profile":{"test":false},"target":{"kind":["bin"],"name":"rdy"},"executable":"/t/gate/rdy","fresh":true}
not json
"#;
        let found = parse_test_binaries(json);
        let keys: Vec<String> = found.iter().map(TestBinary::key).collect();
        assert_eq!(
            keys,
            [
                "rdy-qa/test/cli",
                "rdy-store/lib/rdy_store",
                "rdy-store/test/durability"
            ]
        );
        assert_eq!(stale_units(json), ["rdy-store rdy_store"]);
        assert_eq!(
            package_name("rdy-qa 0.58.0 (path+file:///w)"),
            Some("rdy-qa")
        );
        assert_eq!(
            runner_var("x86_64-pc-windows-msvc"),
            "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER"
        );
        assert_eq!(
            host_of("rustc 1.99.0\nhost: aarch64-apple-darwin\n"),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(
            profile_dir_of(Path::new("/t/gate/deps/cli-3")).as_deref(),
            Some("gate")
        );
        assert_eq!(
            profile_dir_of(Path::new("/t/release/qa-gate")).as_deref(),
            Some("release")
        );
        // the real-disk binaries keep one pass over the flush path
        assert!(on_real_disk("rdy-store", "durability") && on_real_disk("rdy-qa", "store"));
        assert!(!on_real_disk("rdy-qa", "durability"));
    }

    #[test]
    fn wx33_the_running_gate_steps_aside_by_a_name_it_can_clean_up() {
        assert_eq!(aside_name(42), "qa-gate.running-42.exe");
        assert!(is_aside_name(&aside_name(42)));
        assert!(!is_aside_name("qa-gate.exe"));
        assert!(!is_aside_name("qa-gate.running-.exe"));
        assert!(!is_aside_name("qa-gate.running-4x.exe"));
        assert!(!is_aside_name("qa-perf.running-42.exe"));
    }

    /// The real allowances file.
    fn our_allowances() -> Allowances {
        Allowances::parse(include_str!("../gate-allowances.json")).expect("gate-allowances.json")
    }

    #[test]
    fn r67031_lint_steps_need_no_build() {
        let plan = StagePlan::new();
        // the Python CI tests and fmt need nothing but the fetch, so they run beside the build
        for step in [&plan.python, &plan.fmt] {
            assert!(
                step.after.iter().all(|d| d == FETCH_STEP),
                "{} needs {:?}",
                step.id,
                step.after
            );
        }
        // clippy needs the fetch, not the build
        assert_eq!(plan.clippy.after, [FETCH_STEP]);
        // no step that runs tests waits on a lint step
        let lints: Vec<&str> = plan.lint_steps().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(lints, [PYTHON_CI_GATE, FMT_GATE, CLIPPY_GATE]);
        for step in plan.test_steps(&["cli", "store"]) {
            for dep in &step.after {
                assert!(
                    !lints.contains(&dep.as_str()),
                    "{} needs the lint step {dep}",
                    step.id
                );
            }
        }
        // the build and the env probe are still what the tests need
        assert_eq!(plan.workspace.after, [BUILD_STEP, plan.env.id.as_str()]);
        assert_eq!(plan.lib.after, [BUILD_STEP, plan.env.id.as_str()]);
        assert_eq!(plan.discovery.after, [BUILD_STEP]);
        assert_eq!(
            plan.area("cli").after,
            [plan.discovery.id.clone(), plan.env.id.clone()]
        );
    }

    #[test]
    fn r67031_a_lint_failure_still_fails_the_gate() {
        let cases = [
            (PYTHON_CI_GATE, "FAIL: test_budget (test_gate_budget.T)"),
            (
                FMT_GATE,
                "`cargo fmt --check -p rdy-store` failed:\nDiff in crates/rdy-store/src/lib.rs",
            ),
            // clippy keeps the tail of its output, as before
            (
                CLIPPY_GATE,
                "    Checking rdy-qa\nerror: unused variable: `x`",
            ),
        ];
        for (failing, detail) in cases {
            let plan = StagePlan::new();
            let mut stages = Stages::new(false);
            let python = move |label: &str, _: Command, _: Duration| {
                if label == "python ci tests" && failing == PYTHON_CI_GATE {
                    (false, format!("..F\n{detail}\nFAILED (failures=1)\n"))
                } else {
                    (true, String::new())
                }
            };
            let fmt = move |label: &str, _: Command, _: Duration| match label {
                "workspace members" => (true, METADATA.to_string()),
                "fmt rdy-store" if failing == FMT_GATE => {
                    (false, "Diff in crates/rdy-store/src/lib.rs".to_string())
                }
                _ => (true, String::new()),
            };
            let mut lints = Lints::beside_build("linux", python, fmt);
            let (mut gates, _) = build_steps(&mut stages, None, |_, _, _| (true, String::new()));
            lints.start_clippy(&plan, &mut stages, move |label, cmd, _| {
                assert_eq!(label, "clippy");
                assert_eq!(
                    args_of(&cmd),
                    [
                        "clippy",
                        "--workspace",
                        "--all-targets",
                        "--",
                        "-D",
                        "warnings"
                    ]
                );
                if failing == CLIPPY_GATE {
                    (false, format!("{detail}\n"))
                } else {
                    (true, String::new())
                }
            });
            // even when a lint step has ended and failed before them, the test steps run
            let (rows, notes) = lints.finish(&plan, &mut stages);
            assert!(notes.is_empty(), "{notes:?}");
            let mut ran = vec![];
            for step in plan.test_steps(&["cli"]) {
                assert_eq!(
                    stages.blocked(&step),
                    None,
                    "{failing}: {} skipped",
                    step.id
                );
                stages.record(&step, true);
                ran.push(step.id.clone());
                gates.push(Gate::ran(&step.id, true, String::new()));
            }
            assert_eq!(ran.len(), 6, "{failing}");
            gates.extend(rows);
            assert!(
                !report::overall(&gates, &[], true),
                "{failing}: the gate passed"
            );
            let failed: Vec<(&str, &str)> = gates
                .iter()
                .filter(|g| !g.pass)
                .map(|g| (g.name.as_str(), g.detail.as_str()))
                .collect();
            assert_eq!(failed, [(failing, detail)]);
            // the three lint rows, each once
            for lint in plan.lint_steps() {
                assert_eq!(gates.iter().filter(|g| g.name == lint.id).count(), 1);
            }
        }
    }

    #[test]
    fn r67031_linux_pool_orders_by_linux_times() {
        let ours = our_allowances();
        let keys: Vec<String> = ours.platforms["macos"].keys().cloned().collect();
        // the binary with the largest linux allowance starts first, and the order follows the
        // linux allowances
        let order = pool_order(&keys, "linux", &ours);
        let linux = &ours.platforms["linux"];
        let largest = linux
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(k, _)| k.clone())
            .expect("a linux list");
        assert_eq!(keys[order[0]], largest);
        let secs: Vec<f64> = order.iter().map(|&i| linux[&keys[i]]).collect();
        assert!(secs.windows(2).all(|w| w[0] >= w[1]), "{secs:?}");
        // with no linux list, the order is today's: the real-disk binaries, then the keys' order
        let mut none = ours.clone();
        none.platforms.remove("linux");
        let order = pool_order(&keys, "linux", &none);
        let ordered: Vec<&str> = order.iter().map(|&i| keys[i].as_str()).collect();
        let mut today: Vec<&str> = keys
            .iter()
            .map(String::as_str)
            .filter(|k| matches!(*k, "rdy-qa/test/store" | "rdy-store/test/durability"))
            .collect();
        today.extend(
            keys.iter()
                .map(String::as_str)
                .filter(|k| !matches!(*k, "rdy-qa/test/store" | "rdy-store/test/durability")),
        );
        assert_eq!(ordered, today);
        // the macOS order is the macOS allowances' order, as before
        let order = pool_order(&keys, "macos", &ours);
        let mac = &ours.platforms["macos"];
        let secs: Vec<f64> = order.iter().map(|&i| mac[&keys[i]]).collect();
        assert!(secs.windows(2).all(|w| w[0] >= w[1]), "{secs:?}");
        assert_eq!(ours.allowance("linux", "no/such/binary"), 0.0);
    }

    /// The binaries of the 0.67.0 Windows gate (its first report) that took more than 26 s,
    /// slowest first, with their seconds.
    const WINDOWS_0670_SLOW: [(&str, f64); 13] = [
        ("rdy-qa/test/io", 270.4420),
        ("rdy-store/test/durability", 256.0280),
        ("rdy-qa/test/cli", 216.1603),
        ("rdy-daemon/test/windows_lifecycle", 126.3822),
        ("rdy-store/test/format", 98.4424),
        ("rdy-qa/test/release", 92.1601),
        ("rdy-store/test/sync", 82.6306),
        ("rdy-store/test/redaction", 79.9036),
        ("rdy-qa/test/mcp", 74.0485),
        ("rdy-store/test/landing", 71.7934),
        ("rdy-qa/test/wc", 56.2842),
        ("rdy-qa/test/store", 46.6728),
        ("rdy-qa/test/daemon", 45.6092),
    ];

    #[test]
    fn r6801_windows_pool_orders_by_windows_times() {
        let (ours, keys) = windows_tier();
        let keys: Vec<String> = keys.into_iter().collect();
        let windows = &ours.platforms["windows"];
        let order = pool_order(&keys, "windows", &ours);
        // the binary with the largest windows allowance starts first
        let largest = windows
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(k, _)| k.clone())
            .expect("a windows list");
        assert_eq!(keys[order[0]], largest);
        // each slow binary's allowance is its 0.67.0 Windows time times 1.25, rounded up; the
        // split `cli` and `io` areas hold that allowance between their two binaries
        for (key, secs) in WINDOWS_0670_SLOW {
            let held: f64 = std::iter::once(key)
                .chain(
                    SPLIT_HALVES
                        .iter()
                        .filter(|(k, _)| *k == key)
                        .map(|(_, h)| *h),
                )
                .map(|k| windows[k])
                .sum();
            assert_eq!(held, (secs * 1.25).ceil(), "{key}");
        }
        // the pool starts in the allowances' order; the measured binaries that were not split
        // keep their order among themselves
        let secs: Vec<f64> = order.iter().map(|&i| windows[&keys[i]]).collect();
        assert!(secs.windows(2).all(|w| w[0] >= w[1]), "{secs:?}");
        let unsplit: Vec<&str> = WINDOWS_0670_SLOW
            .iter()
            .map(|(k, _)| *k)
            .filter(|k| SPLIT_HALVES.iter().all(|(whole, _)| whole != k))
            .collect();
        let lead: Vec<&str> = order
            .iter()
            .map(|&i| keys[i].as_str())
            .filter(|k| unsplit.contains(k))
            .collect();
        assert_eq!(lead, unsplit);
        // the heavy binaries share the WINDOWS_HEAVY_JOBS lanes: each starts in the lane that
        // ends first, in the pool's order. Ten heavy binaries: the eight areas, two of them in
        // two halves. The lanes' planned sums differ by less than the smallest heavy allowance.
        let heavy: Vec<f64> = order
            .iter()
            .map(|&i| keys[i].as_str())
            .filter(|k| {
                let mut p = k.splitn(3, '/');
                is_heavy(p.next().unwrap(), p.next().unwrap(), p.next().unwrap_or(""))
            })
            .map(|k| windows[k])
            .collect();
        assert_eq!(heavy.len(), 10, "{heavy:?}");
        let mut lanes = vec![0.0_f64; WINDOWS_HEAVY_JOBS];
        for secs in &heavy {
            let first = (0..lanes.len())
                .min_by(|&a, &b| lanes[a].total_cmp(&lanes[b]))
                .unwrap();
            lanes[first] += secs;
        }
        let smallest = heavy.iter().copied().fold(f64::INFINITY, f64::min);
        let spread = lanes.iter().copied().fold(0.0, f64::max)
            - lanes.iter().copied().fold(f64::INFINITY, f64::min);
        assert!(
            spread < smallest,
            "lanes {lanes:?}, smallest heavy allowance {smallest}"
        );
    }

    /// The Windows pool after the 0.70.0 split, with its two halves and with a binary that no
    /// list names, keeps every rule of the pool: each job runs exactly once, at most
    /// BINARY_JOBS at once and at most the heavy cap of rdy-qa areas at once (the Windows arm,
    /// or a capacity candidate of 3 or 4), light binaries keep their slots while the heavy
    /// lanes are full, and the release area waits for its preflight while unrelated work runs.
    #[test]
    fn r700g_windows_order_preserves_dispatch() {
        use std::sync::{Condvar, Mutex};
        const RELEASE: &str = "rdy-qa/test/release";
        let (ours, tier) = windows_tier();
        let mut keys: Vec<String> = tier.into_iter().collect();
        keys.push("rdy-qa/test/unlisted".into());
        keys.push("rdy-store/test/unlisted".into());
        let order = pool_order(&keys, "windows", &ours);
        let mut each = order.clone();
        each.sort();
        assert_eq!(each, (0..keys.len()).collect::<Vec<_>>(), "a permutation");
        // a binary that no list names has no allowance: it starts last, in the keys' order
        let tail: Vec<&str> = order[order.len() - 2..]
            .iter()
            .map(|&i| keys[i].as_str())
            .collect();
        assert_eq!(tail, ["rdy-qa/test/unlisted", "rdy-store/test/unlisted"]);
        // both halves of each split area are in the pool, by their own allowances
        for (whole, half) in SPLIT_HALVES {
            assert!(ours.allowance("windows", whole) > 0.0, "{whole}");
            assert!(ours.allowance("windows", half) > 0.0, "{half}");
        }
        let items: Vec<&str> = order.iter().map(|&i| keys[i].as_str()).collect();
        let heavy = |k: &&str| {
            let mut p = k.splitn(3, '/');
            is_heavy(p.next().unwrap(), p.next().unwrap(), p.next().unwrap_or(""))
        };
        assert_eq!(items.iter().filter(|k| heavy(k)).count(), 11);
        // the Windows arm is 2, or the capacity candidate that passed; never more than the pool,
        // and the real-disk cap stays 2
        assert!((2..=4).contains(&WINDOWS_HEAVY_JOBS) && WINDOWS_HEAVY_JOBS <= BINARY_JOBS);
        assert_eq!(WINDOWS_HEAVY_JOBS.min(REAL_DISK_HEAVY_JOBS), 2);
        assert_eq!(heavy_jobs(false), HEAVY_JOBS.min(REAL_DISK_HEAVY_JOBS));

        #[derive(Default)]
        struct Seen {
            running: usize,
            heavy: usize,
            most: usize,
            most_heavy: usize,
            light_done: usize,
            full: bool,
            ran: Vec<String>,
        }
        #[derive(Clone, Copy)]
        enum Preflight {
            Pass,
            Refuse,
            Panic,
        }
        for cap in [WINDOWS_HEAVY_JOBS, 2, 3, 4] {
            for preflight in [Preflight::Pass, Preflight::Refuse, Preflight::Panic] {
                let seen = Mutex::new(Seen::default());
                let moved = Condvar::new();
                let wait = |why: &str, until: &dyn Fn(&Seen) -> bool| {
                    let s = seen.lock().unwrap();
                    let (s, timeout) = moved
                        .wait_timeout_while(s, Duration::from_secs(60), |s| !until(s))
                        .unwrap();
                    drop(s);
                    assert!(!timeout.timed_out(), "cap {cap}: {why} never happened");
                };
                let needs = |k: &&str| *k == RELEASE;
                let check = PoolCheck::<&str, (), &str> {
                    needs: &needs,
                    // unrelated work runs while the preflight is pending
                    check: Box::new(move || {
                        wait("a job beside the preflight", &|s| !s.ran.is_empty());
                        match preflight {
                            Preflight::Pass => Ok(()),
                            Preflight::Refuse => Err("refused"),
                            Preflight::Panic => panic!("the preflight broke"),
                        }
                    }),
                };
                let run = |k: &&str| {
                    let h = heavy(k);
                    {
                        let mut s = seen.lock().unwrap();
                        s.running += 1;
                        s.most = s.most.max(s.running);
                        if h {
                            s.heavy += 1;
                            s.most_heavy = s.most_heavy.max(s.heavy);
                            s.full |= s.heavy == cap;
                        }
                        moved.notify_all();
                    }
                    // the first heavy jobs hold their lanes until the lanes are full and a light
                    // binary has run beside them
                    if h && !seen.lock().unwrap().full {
                        wait("full heavy lanes and a light binary", &|s| {
                            s.full && s.light_done > 0
                        });
                    }
                    let mut s = seen.lock().unwrap();
                    s.running -= 1;
                    if h {
                        s.heavy -= 1;
                    } else {
                        s.light_done += 1;
                    }
                    s.ran.push(k.to_string());
                    moved.notify_all();
                    k.to_string()
                };
                let pool = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_areas_checked(&items, |_| false, BINARY_JOBS, heavy, cap, Some(check), run)
                }));
                let s = seen.into_inner().unwrap();
                assert!(s.most <= BINARY_JOBS, "cap {cap}: {} at once", s.most);
                assert_eq!(s.most_heavy, cap, "cap {cap}: the heavy lanes");
                let mut ran = s.ran.clone();
                ran.sort();
                let mut want: Vec<String> = items
                    .iter()
                    .filter(|k| matches!(preflight, Preflight::Pass) || **k != RELEASE)
                    .map(|k| k.to_string())
                    .collect();
                want.sort();
                assert_eq!(ran, want, "cap {cap}: each job once");
                match (preflight, pool) {
                    (Preflight::Pass, Ok((out, check))) => {
                        assert!(matches!(check, Some(Ok(()))));
                        let out: Vec<String> = out.into_iter().map(|o| o.expect("ran")).collect();
                        let items: Vec<String> = items.iter().map(|k| k.to_string()).collect();
                        assert_eq!(out, items, "cap {cap}: results in the jobs' order");
                    }
                    (Preflight::Refuse, Ok((out, check))) => {
                        assert!(matches!(check, Some(Err("refused"))));
                        for (k, o) in items.iter().zip(&out) {
                            assert_eq!(o.is_none(), *k == RELEASE, "cap {cap}: {k}");
                        }
                    }
                    (Preflight::Panic, Err(p)) => {
                        assert_eq!(panic_text(p.as_ref()), "the preflight broke");
                    }
                    _ => panic!("cap {cap}: the preflight's outcome is lost"),
                }
            }
        }
    }

    /// The two binaries of each area the 0.70.0 gate split: the original and its second half.
    const SPLIT_HALVES: [(&str, &str); 2] = [
        ("rdy-qa/test/cli", "rdy-qa/test/cli_extra"),
        ("rdy-qa/test/io", "rdy-qa/test/io_more"),
    ];

    /// The second binary of the split `cli` area.
    const CLI_SPLIT_AREA: &str = "rdy-qa/test/cli_more";

    /// The tests that the area binary `tests/<dir>/main.rs` lists, as `cargo test -- --list`
    /// names them (`module::name: test`): each `#[test]` function of each `mod` file, through
    /// inline modules and `#[path]` modules. A module behind the `nightly-tests` feature is not
    /// built in the release tier and is not listed.
    fn listed_tests(dir: &Path) -> BTreeSet<String> {
        fn scan(file: &Path, prefix: &[String], out: &mut BTreeSet<String>) {
            let text = std::fs::read_to_string(file).unwrap_or_else(|e| panic!("{file:?}: {e}"));
            // an inline `mod name {` open: its name, its indent, and whether it is not built
            let mut open: Vec<(String, usize, bool)> = vec![];
            let mut attrs: Vec<&str> = vec![];
            for line in text.lines() {
                let body = line.trim_start();
                let indent = line.len() - body.len();
                if body.starts_with("#[") {
                    attrs.push(body);
                    continue;
                }
                if body.starts_with("//") {
                    continue;
                }
                if body == "}" && open.last().is_some_and(|(_, at, _)| *at == indent) {
                    open.pop();
                    attrs.clear();
                    continue;
                }
                let unbuilt = open.iter().any(|(_, _, skip)| *skip)
                    || attrs.iter().any(|a| a.contains("nightly-tests"));
                let decl = body.strip_prefix("pub ").unwrap_or(body);
                if let Some(rest) = decl.strip_prefix("mod ") {
                    if let Some(name) = rest.strip_suffix(" {") {
                        open.push((name.to_string(), indent, unbuilt));
                    } else if let Some(name) = rest.strip_suffix(';')
                        && !unbuilt
                    {
                        let path = attrs.iter().find_map(|a| {
                            a.strip_prefix("#[path = \"")
                                .and_then(|r| r.strip_suffix("\"]"))
                        });
                        let dir = file.parent().unwrap();
                        let child = match path {
                            Some(p) => dir.join(p),
                            None => dir.join(format!("{name}.rs")),
                        };
                        let mut inner = prefix.to_vec();
                        inner.extend(open.iter().map(|(n, _, _)| n.clone()));
                        inner.push(name.to_string());
                        scan(&child, &inner, out);
                    }
                } else if !unbuilt
                    && attrs.contains(&"#[test]")
                    && let Some(rest) = decl.strip_prefix("async fn ").or(decl.strip_prefix("fn "))
                {
                    let name: String = rest
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    let mut id: Vec<String> = prefix.to_vec();
                    id.extend(open.iter().map(|(n, _, _)| n.clone()));
                    id.push(name);
                    out.insert(format!("{}: test", id.join("::")));
                }
                attrs.clear();
            }
        }
        let mut out = BTreeSet::new();
        let main = dir.join("main.rs");
        let text = std::fs::read_to_string(&main).unwrap();
        for line in text.lines() {
            if let Some(name) = line.strip_prefix("mod ").and_then(|r| r.strip_suffix(';')) {
                scan(
                    &dir.join(format!("{name}.rs")),
                    &[name.to_string()],
                    &mut out,
                );
            }
        }
        out
    }

    /// The tests written into the split binaries after the split, all in `cli_more`: an exact
    /// list, so the frozen identities stay those of the one binary and no other test joins them
    /// unnamed.
    const ADDED_AFTER_SPLIT: &[&str] = &[
        "cli_hooks::r700h_completion_policy_is_child_local: test",
        "cli_hooks_native::r700h_completion_watchdog_kills_descendants: test",
        "cli_query_language::qly5_cli_scope_defaults_and_explicit_scopes_match_the_contract: test",
        "cli_query_language::qly5_existing_flags_and_positional_identity_stay_equal: test",
        "cli_query_language::qly5_four_query_goldens_hold_exact_bytes: test",
        "cli_query_language::qly5_full_250000_rows_are_printed_without_a_cursor: test",
        "cli_query_language::qly5_json_and_daemon_rows_match_without_paging: test",
        "cli_query_language::qly5_live_predecessor_comparison_when_available: test",
        "cli_query_language::qly5_no_stage_stdout_stderr_and_status_are_byte_identical: test",
        "cli_query_language::qly5_pipe_values_and_custom_pack_links_route_correctly: test",
        "cli_query_language::qly5_staged_text_headers_columns_and_values_are_exact: test",
        "cli_query_language::qly6_help_prints_filter_then_query_guide: test",
        "cli_query_language::qly7_cli_query_refusals_keep_the_legacy_filter_branch: test",
    ];

    /// The `cli` area was one binary of 460 tests, and the Windows gate packed its pool around that
    /// one long chain. It is two binaries now, `cli` and `cli_more`. Coverage is the same: the two
    /// binaries list exactly the tests that the one listed (`fixtures/cli-split`, read from
    /// `cargo test -p rdy-qa --test cli -- --list` before the split), each test once, and the
    /// tests added since ([`ADDED_AFTER_SPLIT`]).
    #[test]
    fn r690s_cli_split_keeps_every_test_identity() {
        let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let frozen: BTreeSet<String> =
            include_str!("../fixtures/cli-split/pre-split-identities.txt")
                .lines()
                .map(String::from)
                .collect();
        assert_eq!(frozen.len(), 460);
        // the old `cli` half is two binaries since the 0.70.0 split: `cli` and `cli_extra`
        let (kept, extra) = (
            listed_tests(&tests.join("cli")),
            listed_tests(&tests.join("cli_extra")),
        );
        assert!(kept.is_disjoint(&extra), "{:?}", kept.intersection(&extra));
        let cli: BTreeSet<String> = kept.union(&extra).cloned().collect();
        let more = listed_tests(&tests.join("cli_more"));
        assert!(cli.is_disjoint(&more), "{:?}", cli.intersection(&more));
        let added: BTreeSet<String> = ADDED_AFTER_SPLIT.iter().map(|t| t.to_string()).collect();
        assert!(
            added.is_disjoint(&frozen),
            "{:?}",
            added.intersection(&frozen)
        );
        assert_eq!(
            added.difference(&more).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "added tests that cli_more does not hold"
        );
        let more: BTreeSet<String> = more.difference(&added).cloned().collect();
        let union: BTreeSet<String> = cli.union(&more).cloned().collect();
        assert_eq!(
            frozen.difference(&union).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "tests the split lost"
        );
        assert_eq!(
            union.difference(&frozen).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "tests the split added"
        );
        // about equal halves: neither binary holds more than 55% of the tests
        for half in [&cli, &more] {
            assert!((frozen.len() * 45 / 100..=frozen.len() * 55 / 100).contains(&half.len()));
        }
        // the modules that other files name by path stay in `cli`, with all of their tests
        for module in [
            "cli_sync",
            "cli_rules",
            "cli_hub_auth",
            "cli_hub_keys",
            "cli_daemon_unix",
        ] {
            assert!(tests.join("cli").join(format!("{module}.rs")).is_file());
            assert!(!tests.join("cli_more").join(format!("{module}.rs")).exists());
            assert!(
                !tests
                    .join("cli_extra")
                    .join(format!("{module}.rs"))
                    .exists()
            );
            let own = frozen
                .iter()
                .filter(|t| t.starts_with(&format!("{module}::")));
            assert!(own.clone().count() > 0, "{module}");
            assert!(own.into_iter().all(|t| kept.contains(t)), "{module}");
        }
    }

    /// The native listings of the 0.70.0 split, frozen in `fixtures/gate-split`: each file is
    /// `cargo test -p rdy-qa --release --features gate-graph [--features nightly-tests]
    /// --test cli --test cli_more --test io [--test cli_extra --test io_more] -- --list
    /// [--ignored] --format terse`, run on Linux, macOS and Windows before the split (`pre`, at
    /// the split's base) and after it (`post`), one line `<area> <identity>: test` per test.
    fn split_listing(phase: &str, platform: &str, variant: &str) -> BTreeSet<(String, String)> {
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/gate-split")
            .join(format!("{phase}-{platform}-{variant}.txt"));
        let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{file:?}: {e}"));
        let mut out = BTreeSet::new();
        for line in text.lines() {
            let (area, id) = line
                .split_once(' ')
                .unwrap_or_else(|| panic!("{file:?}: {line:?}"));
            assert!(
                out.insert((area.to_string(), id.to_string())),
                "{file:?}: {line:?} twice"
            );
        }
        out
    }

    /// The 0.70.0 split cut `cli` into `cli` and `cli_extra` and `io` into `io` and `io_more`, whole
    /// modules each. On every gate platform, in the release and the nightly tier, and among the
    /// ignored tests, the two halves of an area list exactly the tests that the one binary
    /// listed, each once, and `cli_more` lists what it did. The tests that only the nightly tier
    /// builds are the ones `nightly_only` counts under the halves that hold them now.
    #[test]
    fn r700g_split_area_unions_match_original_listings() {
        let half_of = |area: &str| match area {
            "cli_extra" => "cli".to_string(),
            "io_more" => "io".to_string(),
            other => other.to_string(),
        };
        let allowances = Allowances::parse(include_str!("../gate-allowances.json")).expect("ours");
        let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let declared: BTreeMap<&str, BTreeSet<String>> =
            ["cli", "cli_extra", "cli_more", "io", "io_more"]
                .into_iter()
                .map(|area| {
                    let main = std::fs::read_to_string(tests.join(area).join("main.rs")).unwrap();
                    let mods = main
                        .lines()
                        .filter_map(|l| l.strip_prefix("mod ")?.strip_suffix(';'))
                        .map(String::from)
                        .collect();
                    (area, mods)
                })
                .collect();
        let frozen_cli: BTreeSet<String> =
            include_str!("../fixtures/cli-split/pre-split-identities.txt")
                .lines()
                .map(String::from)
                .collect();
        for platform in ["linux", "macos", "windows"] {
            let mut listed = BTreeMap::new();
            for variant in ["release", "nightly", "release-ignored", "nightly-ignored"] {
                let pre = split_listing("pre", platform, variant);
                let post = split_listing("post", platform, variant);
                let at = format!("{platform} {variant}");
                if !variant.ends_with("ignored") {
                    let areas = |l: &BTreeSet<(String, String)>| {
                        l.iter().map(|(a, _)| a.clone()).collect::<BTreeSet<_>>()
                    };
                    assert_eq!(areas(&pre), keys_of(&["cli", "cli_more", "io"]), "{at}");
                    assert_eq!(
                        areas(&post),
                        keys_of(&["cli", "cli_extra", "cli_more", "io", "io_more"]),
                        "{at}"
                    );
                }
                // each post test sits in a module its binary declares, and in one binary only
                let mut seen = BTreeSet::new();
                for (area, id) in &post {
                    let module = id.split("::").next().unwrap();
                    assert!(
                        declared[area.as_str()].contains(module),
                        "{at}: {area} {id}"
                    );
                    assert!(seen.insert((half_of(area), id.clone())), "{at}: {id} twice");
                }
                // the halves rejoin into the one binary's listing, test for test
                let rejoined: BTreeSet<(String, String)> = post
                    .iter()
                    .map(|(a, id)| (half_of(a), id.clone()))
                    .collect();
                assert_eq!(
                    pre.difference(&rejoined).collect::<Vec<_>>(),
                    Vec::<&(String, String)>::new(),
                    "{at}: tests the split lost"
                );
                assert_eq!(
                    rejoined.difference(&pre).collect::<Vec<_>>(),
                    Vec::<&(String, String)>::new(),
                    "{at}: tests the split added"
                );
                listed.insert(variant, post);
            }
            // the nightly tier adds what `nightly_only` counts, under the halves' keys
            let (release, nightly) = (&listed["release"], &listed["nightly"]);
            assert!(release.is_subset(nightly), "{platform}");
            let mut added: BTreeMap<String, usize> = BTreeMap::new();
            for (area, _) in nightly.difference(release) {
                *added.entry(format!("rdy-qa/test/{area}")).or_default() += 1;
            }
            let filed: BTreeMap<String, usize> = allowances
                .nightly_only
                .iter()
                .filter(|(k, _)| declared.keys().any(|a| **k == format!("rdy-qa/test/{a}")))
                .map(|(k, n)| (k.clone(), *n))
                .collect();
            assert_eq!(added, filed, "{platform}");
            // the ignored listings are subsets of their tiers
            assert!(listed["release-ignored"].is_subset(release), "{platform}");
            assert!(listed["nightly-ignored"].is_subset(nightly), "{platform}");
        }
        // Linux and macOS list the same tests, and their `cli` and `cli_more` before the split
        // are the 460 that the 0.69.0 split froze
        for platform in ["linux", "macos"] {
            let pre: BTreeSet<String> = split_listing("pre", platform, "release")
                .into_iter()
                .filter(|(a, _)| a == "cli" || a == "cli_more")
                .map(|(_, id)| id)
                .collect();
            assert_eq!(pre, frozen_cli, "{platform}");
        }
        assert_eq!(
            split_listing("post", "linux", "nightly"),
            split_listing("post", "macos", "nightly")
        );
    }

    #[test]
    fn r6801_a_check_that_panics_refuses_its_items_and_panics_after_the_pool() {
        use std::sync::Mutex;
        let ran = Mutex::new(vec![]);
        let needs = |i: &usize| *i == 0;
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_areas_checked(
                &[0_usize, 1, 2],
                |_| false,
                BINARY_JOBS,
                |_| true,
                2,
                Some(PoolCheck::<usize, (), ()> {
                    needs: &needs,
                    check: Box::new(|| panic!("the check broke")),
                }),
                |i| ran.lock().unwrap().push(*i),
            )
        }));
        let p = caught.expect_err("the check's panic goes on");
        assert_eq!(panic_text(p.as_ref()), "the check broke");
        let mut ran = ran.into_inner().unwrap();
        ran.sort();
        assert_eq!(ran, [1, 2], "the item that needs the check never ran");
        // with no check every item runs, as on the capped pool
        let (out, result) = run_areas_checked::<_, _, (), ()>(
            &[3_usize, 4],
            |_| false,
            BINARY_JOBS,
            |_| true,
            1,
            None,
            |i| i * 2,
        );
        assert_eq!((out, result), (vec![Some(6), Some(8)], None));
    }

    #[test]
    fn r6801_a_listing_failure_still_fails_the_gate() {
        // the daemon binary's `--list` exits 101: the run's notes say so in today's words, and
        // the other binary's ids are kept
        let listing = start_guarded_listing(
            vec![exe("engine_read"), exe("daemon")],
            PathBuf::from("/w"),
            |c| match c.get_program().to_str().unwrap() {
                "/t/daemon" => ChildOutput {
                    ok: false,
                    code: Some(101),
                    stderr: "error: could not load the test list".into(),
                    ..ChildOutput::default()
                },
                _ => done(true, 0, "m::ord1_a: test\n"),
            },
        );
        let (guarded, notes) = finish_guarded_listing(Some(listing));
        assert_eq!(
            notes,
            [
                "guarded-id listing failed: `daemon` listing exited with exit 101: error: could not load the test list"
            ]
        );
        assert_eq!(guarded["engine"].iter().collect::<Vec<_>>(), ["ord1"]);
        // with no listing there is nothing to say
        assert_eq!(finish_guarded_listing(None), (BTreeMap::new(), vec![]));
    }

    /// The test binaries of the 0.66.0 release gate (its three reports): Linux and macOS ran the
    /// same 201, the whole-workspace build; Windows ran the 55 of its tier.
    const BASE_WHOLE_BUILD: &str = "\
        rdy-adapter/lib/rdy_adapter rdy-adapter/test/foreign rdy-adapter/test/hub_reads \
        rdy-adapter/test/publication rdy-adapter/test/surface rdy-adapter/test/sync \
        rdy-adapter/test/sync_e2e rdy-check-wasm/lib/rdy_check_wasm rdy-check-wasm/test/compile \
        rdy-check-wasm/test/config rdy-check-wasm/test/example rdy-check-wasm/test/run \
        rdy-cli/bin/rdy rdy-cli/test/cli rdy-cli/test/cli_unix rdy-cli/test/e2e \
        rdy-cli/test/windows_contract rdy-daemon/lib/rdy_daemon rdy-daemon/test/build_handshake \
        rdy-daemon/test/build_id rdy-daemon/test/client rdy-daemon/test/client_unix \
        rdy-daemon/test/common_harness rdy-daemon/test/ctl rdy-daemon/test/hello \
        rdy-daemon/test/history_fetch rdy-daemon/test/hooks rdy-daemon/test/leases \
        rdy-daemon/test/lifecycle rdy-daemon/test/malloc_threshold rdy-daemon/test/ops \
        rdy-daemon/test/read_only rdy-daemon/test/redaction_entries rdy-daemon/test/redaction_wc \
        rdy-daemon/test/rules rdy-daemon/test/session rdy-daemon/test/signing_agent \
        rdy-daemon/test/signing_transport rdy-daemon/test/socket rdy-daemon/test/spawn \
        rdy-daemon/test/start_handoff rdy-daemon/test/windows_identity \
        rdy-daemon/test/windows_layout rdy-daemon/test/windows_lifecycle \
        rdy-daemon/test/windows_pipe rdy-daemon/test/windows_signing rdy-daemon/test/windows_site \
        rdy-daemon/test/windows_stop rdy-daemon/test/writer rdy-diagram/example/arrow_bound \
        rdy-diagram/lib/rdy_diagram rdy-diagram/test/diagram rdy-diagram/test/layout \
        rdy-engine/lib/rdy_engine rdy-engine/test/config rdy-engine/test/core \
        rdy-engine/test/dedup_open rdy-engine/test/disclosure_review rdy-engine/test/history \
        rdy-engine/test/hub rdy-engine/test/hub_publish_wire rdy-engine/test/hub_sync \
        rdy-engine/test/hub_sync_wire rdy-engine/test/identity_grammar rdy-engine/test/materialize \
        rdy-engine/test/perf_budget rdy-engine/test/perf_flat rdy-engine/test/perf_folders \
        rdy-engine/test/plan rdy-engine/test/publication rdy-engine/test/redaction \
        rdy-engine/test/refusal_recovery rdy-engine/test/render_source \
        rdy-engine/test/scope_share_alloc rdy-engine/test/stream_take_alloc rdy-engine/test/sync \
        rdy-engine/test/sync_dump rdy-graph/lib/rdy_graph rdy-graph/test/foreign \
        rdy-graph/test/governing_routes rdy-graph/test/graph rdy-graph/test/publication \
        rdy-graph/test/reaffirm rdy-graph/test/redaction rdy-graph/test/reflects rdy-mcp/lib/rdy_mcp \
        rdy-mcp/test/advisories rdy-mcp/test/bootstrap_instructions rdy-mcp/test/decide_fields \
        rdy-mcp/test/diagram_warnings rdy-mcp/test/hook_params rdy-mcp/test/kungfu_table \
        rdy-mcp/test/lock_causes rdy-mcp/test/order rdy-mcp/test/params rdy-mcp/test/rule_params \
        rdy-mcp/test/tool_listing rdy-mcp/test/tool_reads rdy-mcp/test/tools \
        rdy-mcp/test/windows_contract rdy-model/lib/rdy_model rdy-model/test/assessment \
        rdy-model/test/block rdy-model/test/change rdy-model/test/check_request \
        rdy-model/test/content_order rdy-model/test/dispute rdy-model/test/entity \
        rdy-model/test/foreign rdy-model/test/foreign_block rdy-model/test/golden \
        rdy-model/test/hash_id rdy-model/test/key_from_path rdy-model/test/order_value \
        rdy-model/test/plan rdy-model/test/ported_encoding rdy-model/test/redaction \
        rdy-model/test/reflects_encoding rdy-model/test/repr rdy-model/test/signature \
        rdy-model/test/snapshot_delta rdy-model/test/tracking rdy-model/test/tree rdy-qa/lib/rdy_qa \
        rdy-qa/test/authority rdy-qa/test/brief rdy-qa/test/checks rdy-qa/test/cli rdy-qa/test/code \
        rdy-qa/test/daemon rdy-qa/test/engine rdy-qa/test/engine_read rdy-qa/test/gate \
        rdy-qa/test/invariants rdy-qa/test/io rdy-qa/test/mcp rdy-qa/test/model rdy-qa/test/proposal \
        rdy-qa/test/publication rdy-qa/test/rebase rdy-qa/test/release rdy-qa/test/render \
        rdy-qa/test/render_quality rdy-qa/test/schema rdy-qa/test/store rdy-qa/test/swarm \
        rdy-qa/test/tensions rdy-qa/test/views rdy-qa/test/wc rdy-render/lib/rdy_render \
        rdy-render/test/as_built_process rdy-render/test/copy_markdown rdy-render/test/diagram_cache \
        rdy-render/test/inline rdy-render/test/markdown_import_links rdy-render/test/native_diagrams \
        rdy-render/test/not_found rdy-render/test/one_page rdy-render/test/probe_gate \
        rdy-render/test/process rdy-render/test/publish rdy-render/test/redaction \
        rdy-render/test/render rdy-render/test/render_input_versions \
        rdy-render/test/review_publication rdy-render/test/table_body rdy-schema/lib/rdy_schema \
        rdy-schema/test/areas rdy-schema/test/as_built rdy-schema/test/collapsed \
        rdy-schema/test/coverage rdy-schema/test/dark_figure rdy-schema/test/engine_fields \
        rdy-schema/test/entity_types rdy-schema/test/filter rdy-schema/test/glob \
        rdy-schema/test/instruction rdy-schema/test/pack_roundtrip rdy-schema/test/packs \
        rdy-schema/test/policy rdy-schema/test/publication rdy-schema/test/redaction \
        rdy-schema/test/reflects rdy-schema/test/repo_link rdy-schema/test/rules \
        rdy-schema/test/supporting rdy-schema/test/tensions rdy-schema/test/tensions_across \
        rdy-schema/test/tracking rdy-schema/test/validate rdy-store/lib/rdy_store \
        rdy-store/test/bounded_records rdy-store/test/dump_scan rdy-store/test/durability \
        rdy-store/test/features rdy-store/test/format rdy-store/test/landing \
        rdy-store/test/map_cache_alloc rdy-store/test/redaction rdy-store/test/redaction_dump \
        rdy-store/test/sync";
    const BASE_WINDOWS_TIER: &str = "\
        rdy-cli/bin/rdy rdy-cli/test/cli rdy-cli/test/cli_unix rdy-cli/test/e2e \
        rdy-cli/test/windows_contract rdy-daemon/lib/rdy_daemon rdy-daemon/test/build_handshake \
        rdy-daemon/test/build_id rdy-daemon/test/client rdy-daemon/test/client_unix \
        rdy-daemon/test/common_harness rdy-daemon/test/ctl rdy-daemon/test/hello \
        rdy-daemon/test/hooks rdy-daemon/test/leases rdy-daemon/test/lifecycle \
        rdy-daemon/test/malloc_threshold rdy-daemon/test/ops rdy-daemon/test/read_only \
        rdy-daemon/test/redaction_entries rdy-daemon/test/redaction_wc rdy-daemon/test/rules \
        rdy-daemon/test/session rdy-daemon/test/signing_agent rdy-daemon/test/signing_transport \
        rdy-daemon/test/socket rdy-daemon/test/spawn rdy-daemon/test/start_handoff \
        rdy-daemon/test/windows_identity rdy-daemon/test/windows_layout \
        rdy-daemon/test/windows_lifecycle rdy-daemon/test/windows_pipe \
        rdy-daemon/test/windows_signing rdy-daemon/test/windows_site rdy-daemon/test/windows_stop \
        rdy-daemon/test/writer rdy-mcp/test/windows_contract rdy-qa/test/cli rdy-qa/test/daemon \
        rdy-qa/test/io rdy-qa/test/mcp rdy-qa/test/release rdy-qa/test/store rdy-qa/test/wc \
        rdy-store/lib/rdy_store rdy-store/test/bounded_records rdy-store/test/dump_scan \
        rdy-store/test/durability rdy-store/test/features rdy-store/test/format \
        rdy-store/test/landing rdy-store/test/map_cache_alloc rdy-store/test/redaction \
        rdy-store/test/redaction_dump rdy-store/test/sync";

    /// Each platform's gate job and the platform tier it runs (gate.yml): Windows runs its list,
    /// Linux and macOS run no tier.
    const PLATFORM_TIERS: [(&str, Option<&str>); 3] = [
        ("linux", None),
        ("macos", None),
        ("windows", Some("windows")),
    ];

    #[test]
    fn r67031_every_platform_runs_the_same_binaries() {
        let ours = our_allowances();
        let base = |list: &str| -> BTreeSet<String> {
            list.split_whitespace().map(String::from).collect()
        };
        let (mut whole, mut windows) = (base(BASE_WHOLE_BUILD), base(BASE_WINDOWS_TIER));
        assert_eq!((whole.len(), windows.len()), (201, 55));
        // the `cli` area was split in two after that gate: its second binary joins every list
        for list in [&mut whole, &mut windows] {
            assert!(list.insert(CLI_SPLIT_AREA.to_string()));
        }
        assert_eq!((whole.len(), windows.len()), (202, 56));
        // the `cli` and `io` areas were split once more for the 0.70.0 gate: their second
        // binaries join every list, and no other binary changes
        for list in [&mut whole, &mut windows] {
            for (_, half) in SPLIT_HALVES {
                assert!(list.insert(half.to_string()));
            }
        }
        assert_eq!((whole.len(), windows.len()), (204, 58));
        for binary in [
            "rdy-daemon/test/query_language",
            "rdy-engine/test/query_cost",
            "rdy-schema/test/query",
        ] {
            assert!(whole.insert(binary.to_string()));
        }
        let meta = our_metadata();
        for ((os, tier), want) in PLATFORM_TIERS.into_iter().zip([&whole, &whole, &windows]) {
            assert_eq!(&gate_binaries(&meta, &ours, tier), want, "{os}");
        }
    }

    /// The workspace's packages and their targets, as `cargo metadata` lists them.
    fn our_metadata() -> serde_json::Value {
        let mut metadata = cargo(&[
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ]);
        metadata.current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
        let out = metadata.output().expect("cargo metadata");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// The test executables that the gate's build makes of the targets of `meta`, by binary key.
    /// `args` is that build ([`discover_command`]): the whole workspace, or a platform tier's
    /// packages with its target filters. With no filter Cargo builds every target whose `test`
    /// flag is set. A target that needs a feature is not built: the build turns on none for a
    /// target (r6706).
    fn built_test_targets(meta: &serde_json::Value, args: &[String]) -> BTreeSet<String> {
        let values = |flag: &str| -> BTreeSet<&str> {
            args.windows(2)
                .filter(|w| w[0] == flag)
                .map(|w| w[1].as_str())
                .collect()
        };
        let has = |flag: &str| args.iter().any(|a| a == flag);
        let (packages, tests) = (values("-p"), values("--test"));
        let filtered = has("--lib") || has("--bins") || !tests.is_empty();
        let mut built = BTreeSet::new();
        for p in meta["packages"].as_array().unwrap() {
            let package = p["name"].as_str().unwrap();
            if !has("--workspace") && !packages.contains(package) {
                continue;
            }
            for t in p["targets"].as_array().unwrap() {
                let (kind, name) = (t["kind"][0].as_str().unwrap(), t["name"].as_str().unwrap());
                let selected = if filtered {
                    (kind == "lib" && has("--lib"))
                        || (kind == "bin" && has("--bins"))
                        || (kind == "test" && tests.contains(name))
                } else {
                    t["test"] == true
                };
                let gated = t["required-features"]
                    .as_array()
                    .is_some_and(|f| !f.is_empty());
                if selected && !gated {
                    built.insert(format!("{package}/{kind}/{name}"));
                }
            }
        }
        built
    }

    /// The binaries that the gate of the platform tier `tier` runs, as its own discovery selects
    /// them from the targets of `meta`: of the test executables its build makes, every other
    /// crate's in the tier, rdy-qa's unit tests, and the rdy-qa areas of its plan
    /// ([`report::plan`]) in the tier. The allowances only name a platform tier's selection.
    fn gate_binaries(
        meta: &serde_json::Value,
        ours: &Allowances,
        tier: Option<&str>,
    ) -> BTreeSet<String> {
        let keys = tier.map(|name| ours.platform_tier(name).expect(name));
        let built = built_test_targets(meta, &args_of(&discover_command(keys.as_ref())));
        let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let planned = report::plan(None, &report::test_areas(&tests), true).expect("a plan");
        let (areas, _) = Allowances::split_tier_areas(&planned.files, keys.as_ref());
        built
            .into_iter()
            .filter(|key| {
                let in_tier = keys.as_ref().is_none_or(|k| k.contains(key));
                match key.strip_prefix("rdy-qa/") {
                    None => in_tier,
                    Some(target) => match target.strip_prefix("test/") {
                        Some(area) => areas.iter().any(|a| a == area),
                        // of its other binaries, only the unit tests run
                        None => in_tier && target.starts_with("lib/"),
                    },
                }
            })
            .collect()
    }

    /// The targets of `package` in `meta`.
    fn targets_of<'a>(
        meta: &'a mut serde_json::Value,
        package: &str,
    ) -> &'a mut Vec<serde_json::Value> {
        meta["packages"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|p| p["name"] == package)
            .and_then(|p| p["targets"].as_array_mut())
            .expect(package)
    }

    #[test]
    fn r67032_coverage_reads_discovered_targets() {
        let ours = our_allowances();
        let meta = our_metadata();
        for (os, tier) in PLATFORM_TIERS {
            let now = gate_binaries(&meta, &ours, tier);
            // a target that is gone is gone from the coverage, though every list still names it:
            // a crate's test, and an rdy-qa area's
            for (package, name) in [("rdy-store", "map_cache_alloc"), ("rdy-qa", "cli")] {
                let key = format!("{package}/test/{name}");
                assert!(ours.platforms[os].contains_key(&key), "{os} lists {key}");
                let mut less = meta.clone();
                targets_of(&mut less, package)
                    .retain(|t| !(t["kind"][0] == "test" && t["name"] == name));
                let found = gate_binaries(&less, &ours, tier);
                let lost: Vec<&String> = now.difference(&found).collect();
                assert_eq!(lost, [&key], "{os}");
                assert!(found.is_subset(&now), "{os}");
            }
            // a new target is in the coverage of the whole-workspace build with no list naming it;
            // a platform tier selects only what its list names; and the build makes no target
            // that needs a feature
            let mut more = meta.clone();
            targets_of(&mut more, "rdy-store").extend([
                serde_json::json!({"kind": ["test"], "name": "added", "test": true}),
                serde_json::json!(
                    {"kind": ["test"], "name": "gated", "test": true, "required-features": ["x"]}
                ),
            ]);
            let found = gate_binaries(&more, &ours, tier);
            let gained: Vec<&str> = found.difference(&now).map(String::as_str).collect();
            let want: &[&str] = match tier {
                None => &["rdy-store/test/added"],
                Some(_) => &[],
            };
            assert_eq!(gained, want, "{os}");
        }
    }

    #[test]
    fn r67031_linux_list_names_every_binary() {
        let ours = our_allowances();
        let linux: BTreeSet<&String> = ours
            .platforms
            .get("linux")
            .expect("a linux list")
            .keys()
            .collect();
        let macos: BTreeSet<&String> = ours.platforms["macos"].keys().collect();
        assert_eq!(linux, macos);
        // and Linux has stage allowances, so its stages are checked too
        assert!(ours.stages.contains_key("linux"));
        assert!(
            ours.stage_problems().is_empty(),
            "{:?}",
            ours.stage_problems()
        );
    }

    #[test]
    fn r6706_the_gate_never_builds_the_holdout_target() {
        const TARGET: &str = "holdout";
        const FEATURE: &str = "holdout-tests";
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut metadata = cargo(&[
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ]);
        metadata.current_dir(&root);
        let out = metadata.output().expect("cargo metadata");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let meta: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let packages = meta["packages"].as_array().unwrap();
        // the target is there, outside tests/, and Cargo builds it only with its feature
        let qa = packages.iter().find(|p| p["name"] == "rdy-qa").unwrap();
        let target = qa["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == TARGET)
            .expect("rdy-qa has the holdout target");
        assert_eq!(target["kind"], serde_json::json!(["test"]));
        assert_eq!(target["required-features"], serde_json::json!([FEATURE]));
        let source = Path::new(target["src_path"].as_str().unwrap());
        assert!(
            source.ends_with("rdy-qa/holdout/main.rs"),
            "{}",
            source.display()
        );
        // no feature and no dependency of the workspace turns the feature on
        assert_eq!(qa["features"][FEATURE], serde_json::json!([]));
        for p in packages {
            for (name, enables) in p["features"].as_object().unwrap() {
                assert!(
                    !enables.to_string().contains(FEATURE),
                    "{}: the feature {name} enables {FEATURE}",
                    p["name"]
                );
            }
            for d in p["dependencies"].as_array().unwrap() {
                assert!(
                    !d["features"].to_string().contains(FEATURE),
                    "{}: its dependency {} enables {FEATURE}",
                    p["name"],
                    d["name"]
                );
            }
        }
        // every selection the gate builds, in each tier of each platform
        let ours = our_allowances();
        let mut selections = vec![
            args_of(&discover_command(None)),
            args_of(&clippy_command()),
            probe_selection(None),
            feature_args_for(true)
                .into_iter()
                .map(String::from)
                .collect(),
        ];
        for os in ours.platforms.keys() {
            let keys = ours.platform_tier(os).expect(os);
            assert!(
                !keys.iter().any(|k| k.ends_with("/holdout")),
                "{os} lists the holdout target"
            );
            selections.push(tier_build_args(&keys));
            selections.push(args_of(&discover_command(Some(&keys))));
            selections.push(probe_selection(Some(&keys)));
        }
        for args in &selections {
            assert!(
                !args
                    .iter()
                    .any(|a| a.contains(TARGET) || a == "--all-features"),
                "{args:?}"
            );
        }
        // and the area discovery does not find it
        let areas = report::test_areas(&root.join("crates/rdy-qa/tests"));
        assert!(!areas.is_empty());
        assert!(!areas.iter().any(|a| a.contains(TARGET)), "{areas:?}");
    }
}
