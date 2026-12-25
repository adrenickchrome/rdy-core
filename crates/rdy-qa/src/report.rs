//! The gate report: cargo-test output parsing, guarded defect ids, and the markdown / JSON
//! rendering that `cargo qa` writes to `target/qa/`.
use crate::perf::{Baseline, Measure, Status, Verdict};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Totals from one or more `test result:` lines of cargo-test output.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct TestRun {
    pub passed: usize,
    pub failed: usize,
    pub ignored: usize,
    /// One entry per test that skipped for a missing prerequisite (`skip::SKIP_MARK`),
    /// `<test>: <reason>`. A test that writes the line twice counts once.
    pub skipped: Vec<String>,
    /// The same for a deep-only skip (`skip::DEEP_TAG`): a legitimate exclusion of a standard
    /// run, kept apart from `skipped`.
    pub deep_excluded: Vec<String>,
    /// The names of the tests that completed `ok`, in libtest's order.
    pub completed: Vec<String>,
    pub failures: Vec<String>,
    /// The panic that failed each failing test: its `thread '...' panicked at ...:` header line
    /// and the lines after it. When another panic of the test printed before it, `FIRST_PANIC`
    /// and that first panic follow. Cut to `PANIC_LINES` lines and `PANIC_BYTES` bytes in all
    /// (`parse_cargo_test`).
    pub panics: BTreeMap<String, String>,
}

impl TestRun {
    /// The tests that ran their checks: the libtest successes, less the tests that skipped. A
    /// skipping test returns early and libtest counts it as passed, so it earns no credit. A
    /// skip name is taken off once, and only when libtest names a completion for it (when the
    /// output names no completion at all, every distinct skip name is taken off).
    pub fn executed(&self) -> usize {
        let names: BTreeSet<&str> = self
            .skipped
            .iter()
            .chain(&self.deep_excluded)
            .map(|r| skip_name(r))
            .collect();
        let credited = if self.completed.is_empty() {
            names.len()
        } else {
            names
                .iter()
                .filter(|n| self.completed.iter().any(|d| same_test(n, d)))
                .count()
        };
        self.passed.saturating_sub(credited)
    }
}

/// The test name of a skip record (`<test>: <reason>`).
fn skip_name(record: &str) -> &str {
    record.split_once(": ").map_or(record, |(n, _)| n)
}

/// Whether libtest's `done` (`module::test`) is the test that a skip line names.
fn same_test(skip: &str, done: &str) -> bool {
    done == skip
        || done
            .strip_suffix(skip)
            .is_some_and(|head| head.ends_with("::"))
}

/// The most lines of panic text the report keeps for one test, the marker lines included.
const PANIC_LINES: usize = 40;
/// The most bytes of panic text the report keeps for one test, the marker lines included.
const PANIC_BYTES: usize = 16384;
/// The last line of a panic cut to its limits.
const PANIC_CUT: &str = "[panic text truncated]";
/// The line between the panic that failed a test and the first panic of that test.
const FIRST_PANIC: &str = "[first panic of this test]";

/// One panic being read, bounded as it grows: no line is copied whole before it is checked.
struct Excerpt {
    text: String,
    lines: usize,
    cut: bool,
    max_lines: usize,
    max_bytes: usize,
}

impl Excerpt {
    fn new(max_lines: usize, max_bytes: usize) -> Excerpt {
        Excerpt {
            text: String::new(),
            lines: 0,
            cut: false,
            max_lines,
            max_bytes,
        }
    }

    /// `text` again, inside limits of its own.
    fn fit(text: &str, max_lines: usize, max_bytes: usize) -> String {
        let mut e = Excerpt::new(max_lines, max_bytes);
        for line in text.split('\n') {
            e.push(line);
        }
        e.text
    }

    /// Appends `line`. The first line that would pass either limit cuts the excerpt: it keeps
    /// room for one marker line, drops what does not fit before it, and ignores all later lines.
    fn push(&mut self, line: &str) {
        if self.cut {
            return;
        }
        let sep = usize::from(self.lines > 0);
        if self.lines < self.max_lines && self.text.len() + sep + line.len() <= self.max_bytes {
            self.text.push_str(&"\n"[..sep]);
            self.text.push_str(line);
            self.lines += 1;
            return;
        }
        self.cut = true;
        let keep_lines = self.max_lines - 1;
        let keep_bytes = self.max_bytes - 1 - PANIC_CUT.len();
        // the part of this line that still fits before the marker
        if self.lines < keep_lines {
            let room = keep_bytes.saturating_sub(self.text.len() + sep);
            let end = line.floor_char_boundary(room.min(line.len()));
            if end > 0 {
                self.text.push_str(&"\n"[..sep]);
                self.text.push_str(&line[..end]);
            }
        }
        self.text
            .truncate(self.text.floor_char_boundary(keep_bytes));
        let mut lines = self.text.matches('\n').count() + usize::from(!self.text.is_empty());
        while lines > keep_lines {
            self.text.truncate(self.text.rfind('\n').unwrap_or(0));
            lines -= 1;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(PANIC_CUT);
    }
}

/// Which panic of a `BlockPanics` takes the lines being read.
enum Reading {
    /// No panic header yet, or the panic being read cannot be kept.
    Nothing,
    First,
    Failing,
}

/// The panics of one `---- <name> stdout ----` block. The failing panic is the last one on the
/// thread named `name`, or with none there the last one of the block. Only the first panic and
/// the failing one so far are held, each inside the limits of the whole text.
struct BlockPanics {
    name: String,
    first: Option<Excerpt>,
    /// The failing panic so far, when it is not the first.
    failing: Option<Excerpt>,
    /// Whether the failing panic so far is on the test's thread.
    on_test_thread: bool,
    reading: Reading,
}

impl BlockPanics {
    fn new(name: &str) -> BlockPanics {
        BlockPanics {
            name: name.to_string(),
            first: None,
            failing: None,
            on_test_thread: false,
            reading: Reading::Nothing,
        }
    }

    /// Takes one line of the block.
    fn line(&mut self, line: &str) {
        if let Some(thread) = panic_thread(line) {
            let own = thread == self.name;
            self.reading = if self.first.is_none() {
                self.first = Some(Excerpt::new(PANIC_LINES, PANIC_BYTES));
                self.on_test_thread = own;
                Reading::First
            } else if own || !self.on_test_thread {
                self.failing = Some(Excerpt::new(PANIC_LINES, PANIC_BYTES));
                self.on_test_thread = own;
                Reading::Failing
            } else {
                Reading::Nothing
            };
        }
        let excerpt = match self.reading {
            Reading::Nothing => None,
            Reading::First => self.first.as_mut(),
            Reading::Failing => self.failing.as_mut(),
        };
        if let Some(e) = excerpt {
            e.push(line);
        }
    }

    /// The text the report keeps; `None` for a block with no panic. With two panics each is sure
    /// of half of the room that the marker leaves, and either takes what the other leaves free.
    fn kept(self) -> Option<String> {
        let first = self.first?.text;
        let Some(failing) = self.failing.map(|e| e.text) else {
            return Some(first);
        };
        let lines = PANIC_LINES - 1;
        let bytes = PANIC_BYTES - FIRST_PANIC.len() - 2;
        let count = |text: &str| text.split('\n').count();
        let sure = |used: usize, room: usize| room.saturating_sub(used).max(room - room / 2);
        let cut = Excerpt::fit(
            &failing,
            sure(count(&first), lines),
            sure(first.len(), bytes),
        );
        let first = Excerpt::fit(&first, lines - count(&cut), bytes - cut.len());
        // a cut by one limit can leave room under the other
        let failing = Excerpt::fit(&failing, lines - count(&first), bytes - first.len());
        Some(format!("{failing}\n{FIRST_PANIC}\n{first}"))
    }
}

/// One harness whose `running <n> test(s)` header has been read and whose `test result:` line has
/// not. A `nested` frame is a child that a test of the outer harness ran and printed.
struct Frame {
    n: Option<usize>,
    nested: bool,
}

/// The test count of a libtest `running <n> test(s)` header, at the start of the line or after
/// `test <name> ... ` (a child that printed on the row's line). The count is `None` when the
/// header gives none (`running tests`).
fn running_header(line: &str) -> Option<Option<usize>> {
    let rest = match line.strip_prefix("running ") {
        Some(rest) => rest,
        None => {
            let (head, rest) = line.split_once(" ... running ")?;
            head.starts_with("test ").then_some(rest)?
        }
    };
    let mut words = rest.split_whitespace();
    let first = words.next()?;
    if first == "tests" || first == "test" {
        return Some(None);
    }
    let n = first.parse::<usize>().ok()?;
    matches!(words.next(), Some("test" | "tests")).then_some(Some(n))
}

/// Sums every `test result:` line, collects the skip lines (`skip::SKIP_MARK`), collects the
/// names of `test <name> ... FAILED` lines, and keeps the panic that failed each failing test.
/// In a `---- <name> stdout ----` block a panic is the lines from a
/// `thread '<thread>' panicked at <location>:` header (`panic_thread`), the header included, up
/// to the next output header, panic header, `failures:` or `test result:` line. The failing
/// panic is the last one on the thread named `<name>`, or with none there the last one of the
/// block. When it is not the first panic of the block, the text is the failing panic, the
/// `FIRST_PANIC` line and the first panic (`BlockPanics`). A panic is kept only for a test named
/// as failing. Skips and failed names are read from every line, whether or not a panic is being
/// read.
///
/// A counter is read only from the `test result:` line of the harness that owns it. A
/// `running <n> tests` header opens a harness; a header while another harness is open (in a
/// captured block, after `test <name> ... `, or among the rows of a `--nocapture` run) is a
/// child's, and cargo's `Running <binary>` line closes every harness. A result line closes the nearest open
/// harness whose count is the line's passed + failed + ignored + measured, and only an outer
/// harness's line is added: a child's summary, ignored rows and `ok` rows earn the outer no
/// pass. An outer harness with no result line (truncated output) counts nothing, so a later
/// binary's header with no `Running` line before it counts as a child; a failing
/// row is kept wherever it is read. Output with no header at all is one harness.
pub fn parse_cargo_test(output: &str) -> TestRun {
    let mut run = TestRun::default();
    // the panics of the block being read; none outside a block, or when its test has a text
    let mut block: Option<BlockPanics> = None;
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    let mut skip_seen: BTreeSet<String> = BTreeSet::new();
    let mut frames: Vec<Frame> = Vec::new();
    // stores the block's text, once the block or the input ends
    fn flush(found: &mut BTreeMap<String, String>, block: &mut Option<BlockPanics>) {
        if let Some(b) = block.take() {
            let name = b.name.clone();
            if let Some(text) = b.kept() {
                found.entry(name).or_insert(text);
            }
        }
    }
    for line in output.lines() {
        if let Some(i) = line.find(crate::skip::SKIP_MARK) {
            let rest = line[i + crate::skip::SKIP_MARK.len()..].trim();
            // a second record for the same test is ignored
            if skip_seen.insert(skip_name(rest).to_string()) {
                if crate::skip::is_deep(rest) {
                    run.deep_excluded.push(rest.to_string());
                } else {
                    run.skipped.push(rest.to_string());
                }
            }
        }
        let header = line
            .strip_prefix("---- ")
            .and_then(|r| r.strip_suffix(" stdout ----"));
        let stop = line == "failures:" || line.starts_with("test result:");
        // cargo names each binary it starts: no harness is open before that line
        let starts_binary = line.trim_start().starts_with("Running ")
            || line.trim_start().starts_with("Doc-tests ");
        if starts_binary {
            frames.clear();
        }
        if let Some(n) = running_header(line) {
            frames.push(Frame {
                n,
                nested: !frames.is_empty(),
            });
        }
        if let Some(name) = header {
            flush(&mut found, &mut block);
            block = (!found.contains_key(name)).then(|| BlockPanics::new(name));
        } else if stop {
            flush(&mut found, &mut block);
        } else if let Some(b) = &mut block {
            b.line(line);
        }
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("test result:") {
            let (mut passed, mut failed, mut ignored, mut measured) = (0, 0, 0, 0);
            for part in rest.split([';', '.']) {
                let mut words = part.split_whitespace();
                if let (Some(n), Some(what)) = (words.next(), words.next())
                    && let Ok(n) = n.parse::<usize>()
                {
                    match what {
                        "passed" => passed += n,
                        "failed" => failed += n,
                        "ignored" => ignored += n,
                        "measured" => measured += n,
                        _ => {}
                    }
                }
            }
            let total = passed + failed + ignored + measured;
            // the nearest open harness that this line closes, else the lone outer one
            let owner = frames
                .iter()
                .rposition(|f| f.n.is_none_or(|n| n == total))
                .or_else(|| (frames.len() == 1 && !frames[0].nested).then_some(0));
            let owned = match owner {
                Some(i) => {
                    let nested = frames[i].nested;
                    frames.truncate(i);
                    !nested
                }
                // output with no header at all
                None => frames.is_empty(),
            };
            if owned {
                run.passed += passed;
                run.failed += failed;
                run.ignored += ignored;
            }
        } else if let Some(rest) = line.strip_prefix("test ")
            && let Some(name) = rest.strip_suffix(" ... FAILED")
        {
            run.failures.push(result_name(name).to_string());
        } else if let Some(rest) = line.strip_prefix("test ")
            && let Some(name) = rest.strip_suffix(" ... ok")
            && frames.iter().all(|f| !f.nested)
        {
            run.completed.push(result_name(name).to_string());
        }
    }
    flush(&mut found, &mut block);
    found.retain(|name, _| run.failures.contains(name));
    run.panics = found;
    run
}

/// The test a result line names. A test that runs its own binary as a crashing child leaves
/// the start of a line, `test <child> ... `, with no result, and the next result is appended to
/// it (`test <child> ... test <name> ... FAILED`). The name is what follows the last
/// `... test `.
fn result_name(name: &str) -> &str {
    name.rsplit(" ... test ").next().unwrap_or(name)
}

/// The listed tests of one test binary that its output gives no result for.
#[derive(Debug, PartialEq)]
pub struct Unfinished {
    /// How many tests the binary's `--list` names.
    pub listed: usize,
    /// Those with no result row, in list order. The flag says that libtest reported the test as
    /// running for over 60 seconds.
    pub tests: Vec<(String, bool)>,
}

/// The tests of `list_stdout` (a binary's `--list`: its `<name>: test` lines) with no result row
/// in `output`, the text captured from a run of that binary. A result row is `test <name> ... `
/// and then `ok`, `FAILED`, `ignored` or `ignored, <reason>`; libtest's ` - should panic` is not
/// part of the name, and a partial line before the row is dropped (`result_name`).
pub fn unfinished_tests(list_stdout: &str, output: &str) -> Unfinished {
    let mut done = BTreeSet::new();
    let mut slow = BTreeSet::new();
    let name_of = |head| {
        let name = result_name(head);
        name.strip_suffix(" - should panic").unwrap_or(name)
    };
    for line in output.lines() {
        let Some(rest) = line.trim().strip_prefix("test ") else {
            continue;
        };
        if let Some(head) = rest.strip_suffix(" has been running for over 60 seconds") {
            slow.insert(name_of(head));
        } else if let Some((head, _)) = rest.split_once(" ... ignored, ").or_else(|| {
            rest.rsplit_once(" ... ")
                .filter(|(_, result)| matches!(*result, "ok" | "FAILED" | "ignored"))
        }) {
            done.insert(name_of(head));
        }
    }
    let listed: Vec<&str> = list_stdout
        .lines()
        .filter_map(|l| l.strip_suffix(": test"))
        .collect();
    Unfinished {
        listed: listed.len(),
        tests: listed
            .into_iter()
            .filter(|name| !done.contains(name))
            .map(|name| (name.to_string(), slow.contains(name)))
            .collect(),
    }
}

/// The failing tests of one report area, in the given order, as a Markdown list. A test with
/// a panic excerpt is followed by a blank line and the excerpt, every line indented eight
/// spaces (an indented code block under the item, so a fence inside the excerpt ends nothing),
/// and a blank line. Empty for no names.
pub fn failure_lines(failures: &[String], panics: &BTreeMap<String, String>) -> String {
    let mut s = String::new();
    for f in failures {
        let _ = writeln!(s, "- `{f}`");
        if let Some(p) = panics.get(f) {
            s.push('\n');
            for l in p.split('\n') {
                let _ = writeln!(s, "        {l}");
            }
            s.push('\n');
        }
    }
    s
}

/// The failures of one failed test binary, from its parsed run and its stderr. The run is the
/// same parse the areas use. A run that names no failing test (a crash, a timeout) gives one
/// failure with no test and the last 20 lines of `stderr`.
pub fn binary_failures(binary: &str, run: &TestRun, stderr: &str) -> Vec<BinaryFailure> {
    if run.failures.is_empty() {
        let text = tail(stderr, 20);
        return vec![BinaryFailure {
            binary: binary.to_string(),
            test: None,
            panic: (!text.is_empty()).then_some(text),
        }];
    }
    run.failures
        .iter()
        .map(|name| BinaryFailure {
            binary: binary.to_string(),
            test: Some(name.clone()),
            panic: run.panics.get(name).cloned(),
        })
        .collect()
}

/// The "Failing in" sections of the failures of failed test binaries, one per binary in the
/// order of first appearance, in the form of the area sections: `suffix` follows the binary name
/// in the heading. A binary with no named test says so and keeps its stderr tail as an indented
/// block. Empty for no failures.
pub fn binary_failure_sections(failures: &[BinaryFailure], suffix: &str) -> String {
    let mut order: Vec<&str> = vec![];
    for f in failures {
        if !order.contains(&f.binary.as_str()) {
            order.push(&f.binary);
        }
    }
    let mut s = String::new();
    for binary in order {
        let _ = writeln!(s, "\nFailing in `{binary}`{suffix}:");
        let mine = || failures.iter().filter(|f| f.binary == binary);
        let names: Vec<String> = mine().filter_map(|f| f.test.clone()).collect();
        let panics: BTreeMap<String, String> = mine()
            .filter_map(|f| Some((f.test.clone()?, f.panic.clone()?)))
            .collect();
        if names.is_empty() {
            let _ = writeln!(
                s,
                "- (the test binary failed without naming a test; see its output)"
            );
            if let Some(text) = mine().find_map(|f| f.panic.as_deref()) {
                s.push('\n');
                for l in text.split('\n') {
                    let _ = writeln!(s, "        {l}");
                }
                s.push('\n');
            }
        }
        s += &failure_lines(&names, &panics);
    }
    s
}

/// The cargo arguments of the gate's one build in a run with no platform tier: every test of the
/// workspace, rdy-qa's included, and the `rdy` binary, in the gate profile, with one JSON record
/// per artifact. The gate then starts every test binary itself, so every binary runs whatever
/// another one did. A platform tier replaces `--workspace` with its own selection
/// ([`crate::gate_steps::discover_command`]).
pub const WORKSPACE_TEST_ARGS: [&str; 7] = [
    "test",
    "--workspace",
    "--profile",
    "gate",
    "--no-run",
    "--locked",
    "--message-format=json",
];

/// The detail of the workspace-tests gate step: the counts, then (when tests failed) the failing
/// names with their panic excerpts, then (when the step failed) the last 20 lines of `output`,
/// then a note when no test ran.
pub fn workspace_test_detail(ok: bool, run: &TestRun, output: &str) -> String {
    let mut detail = format!(
        "{} passed, {} failed, {} ignored, {} skipped",
        run.passed,
        run.failed,
        run.ignored,
        run.skipped.len()
    );
    if !run.failures.is_empty() {
        detail += "\n\n";
        detail += &failure_lines(&run.failures, &run.panics);
    }
    if !ok {
        if !detail.ends_with('\n') {
            detail.push('\n');
        }
        detail += &tail(output, 20);
    }
    if ran_nothing(run) {
        detail += " (no tests ran)";
    }
    detail
}

/// `<thread>` of a `thread '<thread>' panicked at <location>:` line. Newer toolchains print the
/// thread id too (`thread '<thread>' (<id>) panicked at`). A panic on a thread the test spawned
/// counts: it is often the cause of the test's own panic.
fn panic_thread(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("thread '")?;
    let (thread, rest) = rest.split_once("' ")?;
    let rest = match rest.strip_prefix('(') {
        Some(r) => {
            let (id, r) = r.split_once(") ")?;
            id.chars().all(|c| c.is_ascii_digit()).then_some(r)?
        }
        None => rest,
    };
    rest.strip_prefix("panicked at ")?.strip_suffix(':')?;
    Some(thread)
}

/// The pinned-defect ids (`ord1`, `blob1`, ...) of `cargo test -- --list` output, per area.
/// The area is `area_of(<binary>)` for a `Running tests/<binary>/main.rs (...)` header, so the
/// two engine binaries are the one `engine` area; any other header (the `Running unittests ...`
/// ones) sets no area.
pub fn guarded_ids(list_output: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut area: Option<String> = None;
    for line in list_output.lines() {
        let t = line.trim().replace('\\', "/");
        let t = t.as_str();
        if let Some(rest) = t.strip_prefix("Running ") {
            area = rest
                .split_whitespace()
                .find_map(|w| w.strip_prefix("tests/"))
                .and_then(|f| f.strip_suffix("/main.rs"))
                .filter(|a| !a.is_empty() && !a.contains('/'))
                .map(|a| area_of(a).to_string());
            continue;
        }
        if let Some(area) = &area {
            add_guarded_line(&mut out, area, t);
        }
    }
    out
}

/// Adds the pinned-defect id of one `<test>: test` line of `--list` output to `area`.
fn add_guarded_line(out: &mut BTreeMap<String, BTreeSet<String>>, area: &str, line: &str) {
    if let Some(name) = line.trim().strip_suffix(": test")
        && let Some(id) = guard_id(name)
    {
        out.entry(area.to_string()).or_default().insert(id);
    }
}

/// Adds the pinned-defect ids that the `--list` output of one test executable names, to the area
/// of its binary (`area_of(binary)`). The listing needs no `Running` header: the binary name
/// comes from Cargo's artifact record.
pub fn add_guarded_listing(
    out: &mut BTreeMap<String, BTreeSet<String>>,
    binary: &str,
    list_stdout: &str,
) {
    let area = area_of(binary);
    for line in list_stdout.lines() {
        add_guarded_line(out, area, line);
    }
}

/// The `--only` area that runs the perf tier alone.
pub const PERF_AREA: &str = "perf";

/// What one `cargo qa` run executes. The release build of `rdy-cli` always runs.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// fmt, clippy and the workspace tests (outside `rdy-qa`).
    pub checks: bool,
    /// The `rdy-qa` area test binaries (`tests/<area>/main.rs`) to run.
    pub files: Vec<String>,
    /// The `rdy-qa` unit tests.
    pub lib: bool,
    /// The perf-regression tier.
    pub perf: bool,
    /// The guarded-id listing for the report.
    pub guarded: bool,
}

/// The plan for `--only <area>` (or a full run), given the `rdy-qa` test binaries.
/// - no `--only`: everything (perf unless `--skip-perf`);
/// - `--only perf`: the build and the perf tier only;
/// - `--only <area>`: fmt, clippy, the workspace tests, that area's `rdy-qa` test binaries, the
///   `rdy-qa` unit tests and the perf tier (unless `--skip-perf`).
pub fn plan(only: Option<&str>, files: &[String], skip_perf: bool) -> Result<Plan, String> {
    match only {
        Some(PERF_AREA) if skip_perf => Err("--only perf with --skip-perf runs nothing".into()),
        Some(PERF_AREA) => Ok(Plan {
            checks: false,
            files: vec![],
            lib: false,
            perf: true,
            guarded: false,
        }),
        None if files.is_empty() => Err(
            "no rdy-qa test areas under crates/rdy-qa/tests: the gate would run no area binary"
                .into(),
        ),
        _ => {
            let chosen: Vec<String> = files
                .iter()
                .filter(|f| only.is_none_or(|a| area_of(f) == a))
                .cloned()
                .collect();
            if let Some(a) = only
                && chosen.is_empty()
            {
                let mut known: BTreeSet<&str> = files.iter().map(|f| area_of(f)).collect();
                known.insert(PERF_AREA);
                let known: Vec<&str> = known.into_iter().collect();
                return Err(format!("unknown area `{a}`; known: {}", known.join(", ")));
            }
            Ok(Plan {
                checks: true,
                files: chosen,
                lib: true,
                perf: !skip_perf,
                guarded: true,
            })
        }
    }
}

/// Test binaries that report under another area: the two engine binaries are one area, and so
/// are the two halves of `cli` and of `io`. `cli_more` is an area of its own.
const GROUPED: &[(&str, &str)] = &[
    ("engine_read", "engine"),
    ("cli_extra", "cli"),
    ("io_more", "io"),
];

/// The area of the test binary `tests/<dir>/main.rs`: its directory name, unless `GROUPED` maps
/// it to another area (`engine_read` -> `engine`, `cli_extra` -> `cli`, `io_more` -> `io`).
/// `entity_search` is its own area.
pub fn area_of(dir: &str) -> &str {
    GROUPED
        .iter()
        .find(|(d, _)| *d == dir)
        .map_or(dir, |(_, area)| area)
}

/// `ord1_append_after_a_tie` -> `ord1` (`^[a-z]+\d+_`).
fn guard_id(name: &str) -> Option<String> {
    let name = name.rsplit("::").next().unwrap_or(name);
    let (id, _) = name.split_once('_')?;
    let letters = id.chars().take_while(|c| c.is_ascii_lowercase()).count();
    let digits = id.len() - letters;
    (letters > 0 && digits > 0 && id[letters..].chars().all(|c| c.is_ascii_digit()))
        .then(|| id.to_string())
}

/// The paths directly under `dir`, sorted; none when it cannot be read.
fn dir_paths(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn name_of(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn is_rs_file(p: &Path) -> bool {
    p.is_file() && p.extension().is_some_and(|e| e == "rs")
}

/// True when `dir` holds a `.rs` file at any depth (a directory without one is data).
fn holds_rs(dir: &Path) -> bool {
    dir_paths(dir)
        .iter()
        .any(|p| is_rs_file(p) || (p.is_dir() && holds_rs(p)))
}

/// The `rdy-qa` test binaries: the sorted names of the directories directly under `tests_dir`
/// that hold a `main.rs`, one test binary each. An area (`area_of`) may be more than one
/// binary: `engine` and `engine_read` are the `engine` area.
pub fn test_areas(tests_dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = dir_paths(tests_dir)
        .iter()
        .filter(|p| p.join("main.rs").is_file())
        .map(|p| name_of(p))
        .collect();
    v.sort();
    v
}

/// The folder of shared test helpers (no test binary of its own).
const SUPPORT_DIR: &str = "support";

/// What is wrong with the test layout (one test binary per area, `tests/<area>/main.rs`
/// with one `mod <stem>;` line per test file), one message per problem, sorted. Empty when
/// the layout is right. A test file without its `mod` line compiles and never runs.
pub fn layout_problems(tests_dir: &Path) -> Vec<String> {
    let mut out = vec![];
    // read here, not through `dir_paths`: an unreadable tests dir must not look like an empty one
    if let Err(e) = std::fs::read_dir(tests_dir) {
        return vec![format!("tests/ cannot be read: {e}")];
    }
    for p in dir_paths(tests_dir) {
        let name = name_of(&p);
        if is_rs_file(&p) {
            out.push(format!(
                "tests/{name} is not in an area: run rdy-split-tests.py"
            ));
            continue;
        }
        if !p.is_dir() || !holds_rs(&p) {
            continue;
        }
        // `tests/support/` holds helpers that areas include with `#[path]`; it is no test binary.
        // A `#[test]` there would run once per area that includes it, so tests stay in an area.
        if name == SUPPORT_DIR {
            for f in dir_paths(&p).into_iter().filter(|f| is_rs_file(f)) {
                if std::fs::read_to_string(&f)
                    .unwrap_or_default()
                    .contains("#[test]")
                {
                    out.push(format!(
                        "tests/{name}/{} holds a test: move it to an area",
                        name_of(&f)
                    ));
                }
            }
            continue;
        }
        let main = p.join("main.rs");
        if !main.is_file() {
            out.push(format!("tests/{name}/ has test files but no main.rs"));
            continue;
        }
        let text = std::fs::read_to_string(&main).unwrap_or_default();
        let mut mods: BTreeMap<String, usize> = BTreeMap::new();
        for line in text.lines() {
            if let Some(stem) = line
                .trim()
                .strip_prefix("mod ")
                .and_then(|r| r.strip_suffix(';'))
            {
                *mods.entry(stem.trim().to_string()).or_default() += 1;
            }
        }
        for (stem, n) in &mods {
            if *n > 1 {
                out.push(format!("tests/{name}/main.rs: mod {stem} twice"));
            }
            if !p.join(format!("{stem}.rs")).is_file() && !p.join(stem).join("mod.rs").is_file() {
                out.push(format!("tests/{name}/main.rs: mod {stem} has no file"));
            }
        }
        for f in dir_paths(&p).iter().filter(|f| is_rs_file(f)) {
            let stem = f
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if stem != "main" && !mods.contains_key(&stem) {
                out.push(format!(
                    "tests/{name}/{stem}.rs has no mod line in tests/{name}/main.rs: it never runs"
                ));
            }
        }
    }
    out.sort();
    out
}

/// One build/lint/test gate step.
#[derive(Clone, Debug, Serialize)]
pub struct Gate {
    pub name: String,
    pub pass: bool,
    /// Passed/failed/ignored counts for test steps; empty otherwise.
    pub detail: String,
    /// The failing tests of the failed test binaries of this step, with their panic text; empty
    /// for a step that runs no test binary or whose binaries passed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<BinaryFailure>,
    /// Whether the step ran, or was skipped after a step it needs failed.
    #[serde(flatten)]
    pub state: RowState,
}

/// One failure of one test binary: the binary key (`<package>/<kind>/<name>`), the failing test,
/// and its panic text. A binary that failed without naming a test (a crash or a timeout) has no
/// `test`, and its `panic` is the last 20 lines of its stderr.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BinaryFailure {
    pub binary: String,
    pub test: Option<String>,
    pub panic: Option<String>,
}

/// Whether a gate row's step ran. A skipped step never passes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RowState {
    #[default]
    Ran,
    /// Not run: `after`, a step it needs, failed (the gate runs without `--all-stages`).
    Skipped { after: crate::gate_steps::StepId },
    /// A warning: it names what to fix and leaves the verdict as it is (a run over its time
    /// target, a binary or stage over its allowance).
    Warning,
}

impl Gate {
    /// The row of a step that ran.
    pub fn ran(name: &str, pass: bool, detail: String) -> Gate {
        Gate {
            name: name.into(),
            pass,
            detail,
            failures: vec![],
            state: RowState::Ran,
        }
    }

    /// A warning row: it passes, so the verdict stays, and its result cell is `WARN`.
    pub fn warn(name: &str, detail: String) -> Gate {
        Gate {
            name: name.into(),
            pass: true,
            detail,
            failures: vec![],
            state: RowState::Warning,
        }
    }

    /// The row of a step skipped after the failed step `after`.
    pub fn skipped(name: &str, after: crate::gate_steps::StepId) -> Gate {
        Gate {
            name: name.into(),
            pass: false,
            detail: String::new(),
            failures: vec![],
            state: RowState::Skipped { after },
        }
    }
}

/// The result cell of a gate row: PASS, FAIL or `SKIPPED (after <step> failed)`.
pub fn gate_result(g: &Gate) -> String {
    match &g.state {
        RowState::Ran => mark(g.pass).to_string(),
        RowState::Warning => "WARN".to_string(),
        RowState::Skipped { after } => format!("SKIPPED (after {after} failed)"),
    }
}

/// One area of the `rdy-qa` hardening suite.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Area {
    pub name: String,
    pub passed: usize,
    pub failed: usize,
    pub ignored: usize,
    /// Tests that ran no check because a prerequisite is missing (`TestRun::skipped`).
    pub skipped: usize,
    /// The skip lines, `<test>: <reason>`.
    pub skip_lines: Vec<String>,
    /// Deep-only tests that a standard run leaves out (`TestRun::deep_excluded`). They are not
    /// prerequisite skips and earn no execution credit.
    pub deep_excluded: usize,
    /// The deep-only skip lines, `<test>: (deep) <reason>`.
    pub deep_lines: Vec<String>,
    /// One row of evidence per test binary of the area.
    pub binaries: Vec<BinaryRun>,
    /// False when a test binary exited non-zero, even if no test is named as failing
    /// (a compile error, a crash).
    pub ok: bool,
    pub failures: Vec<String>,
    /// The panic that failed each failing test (`TestRun::panics`).
    pub panics: BTreeMap<String, String>,
}

/// What one test binary did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryState {
    /// It exited zero, no test failed, and at least one test ran its checks.
    Executed,
    /// It exited non-zero or a test failed. A failed test is executed, and the gate fails.
    Failed,
    /// It exited zero and ran no checks: it is empty, every test is ignored, or every test that
    /// completed skipped. This is never a pass.
    Unexecuted,
    /// The gate found no test executable for it.
    Missing,
}

impl BinaryState {
    pub fn label(self) -> &'static str {
        match self {
            BinaryState::Executed => "executed",
            BinaryState::Failed => "failed",
            BinaryState::Unexecuted => "not executed",
            BinaryState::Missing => "missing",
        }
    }
}

/// The evidence of one test binary, kept in its area.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct BinaryRun {
    pub name: String,
    /// False when no test executable was found for the binary.
    pub found: bool,
    /// Whether the binary exited zero.
    pub exit_ok: bool,
    /// The exit status as text: `exit 0`, `exit 101`, `no exit code`, or `not run`.
    pub exit: String,
    pub passed: usize,
    pub failed: usize,
    pub ignored: usize,
    /// Tests that skipped for a missing prerequisite.
    pub skipped: usize,
    /// Deep-only tests left out of this run.
    pub deep_excluded: usize,
    /// Tests that ran their checks (`TestRun::executed`).
    pub executed: usize,
}

impl BinaryRun {
    pub fn state(&self) -> BinaryState {
        if !self.found {
            BinaryState::Missing
        } else if !self.exit_ok || self.failed > 0 {
            BinaryState::Failed
        } else if self.executed == 0 {
            BinaryState::Unexecuted
        } else {
            BinaryState::Executed
        }
    }
}

/// Adds one `rdy-qa` test binary's run to the report's area rows, under `area_of(binary)`: an
/// area of more than one binary (`engine`, `engine_read`) is one row with their sums, and each
/// binary keeps its own evidence row.
pub fn add_run(areas: &mut Vec<Area>, binary: &str, ok: bool, run: TestRun) {
    let exit = if ok { "exit 0" } else { "failed" };
    add_run_with_exit(areas, binary, ok, exit, run);
}

/// `add_run` with the binary's exit status as text.
pub fn add_run_with_exit(areas: &mut Vec<Area>, binary: &str, ok: bool, exit: &str, run: TestRun) {
    let evidence = BinaryRun {
        name: binary.to_string(),
        found: true,
        exit_ok: ok,
        exit: exit.to_string(),
        passed: run.passed,
        failed: run.failed,
        ignored: run.ignored,
        skipped: run.skipped.len(),
        deep_excluded: run.deep_excluded.len(),
        executed: run.executed(),
    };
    let area = area_row(areas, binary);
    area.passed += run.passed;
    area.failed += run.failed;
    area.ignored += run.ignored;
    area.skipped += run.skipped.len();
    area.skip_lines.extend(run.skipped);
    area.deep_excluded += run.deep_excluded.len();
    area.deep_lines.extend(run.deep_excluded);
    area.ok &= ok;
    area.failures.extend(run.failures);
    for (name, panic) in run.panics {
        area.panics.entry(name).or_insert(panic);
    }
    area.binaries.push(evidence);
}

/// Adds a binary that has no test executable: its area fails, whatever its sibling binaries did.
pub fn add_missing(areas: &mut Vec<Area>, binary: &str) {
    let area = area_row(areas, binary);
    area.ok = false;
    area.binaries.push(BinaryRun {
        name: binary.to_string(),
        exit: "not run".into(),
        ..BinaryRun::default()
    });
}

/// The row of `binary`'s area, added (passing, empty) when it is not there yet.
fn area_row<'a>(areas: &'a mut Vec<Area>, binary: &str) -> &'a mut Area {
    let name = area_of(binary);
    let at = match areas.iter().position(|a| a.name == name) {
        Some(i) => i,
        None => {
            areas.push(Area {
                name: name.to_string(),
                ok: true,
                ..Area::default()
            });
            areas.len() - 1
        }
    };
    &mut areas[at]
}

/// The gate's exit status: zero only for a passing report.
pub fn exit_code(pass: bool) -> i32 {
    if pass { 0 } else { 1 }
}

/// The tests this OS does not compile, as `<file>: <test>`, from Task 32's manifest. Only Windows
/// compiles the `#[cfg(unix)]` tests out, so every other OS has none.
pub fn os_excluded() -> Vec<String> {
    if cfg!(windows) {
        crate::platform::exclusions::names()
            .into_iter()
            .map(|(f, t)| format!("{f}: {t}"))
            .collect()
    } else {
        vec![]
    }
}

/// The expected binaries (`crates/rdy-qa/tests/<dir>`) that Cargo's artifact record does not
/// list, one line each. The gate checks this before it runs a binary, so a missing area cannot
/// pass by its absence.
pub fn missing_binaries(expected: &[String], found: &[String]) -> Vec<String> {
    expected
        .iter()
        .filter(|e| !found.contains(e))
        .map(|e| format!("`{e}`: no test executable was built for tests/{e}/main.rs"))
        .collect()
}

/// One timed child of the gate: its label, seconds, result, and when it ended (seconds since
/// the gate started).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StageRecord {
    pub label: String,
    pub secs: f64,
    pub ok: bool,
    pub ended_at: f64,
}

/// One row of the report's `## Timing` table.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StageTime {
    pub stage: String,
    pub secs: f64,
    pub ok: bool,
}

/// Where the minutes of a gate run went.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Timing {
    /// Seconds the run waited for the gate lock, when the caller knows it.
    pub queue_secs: Option<f64>,
    pub stages: Vec<StageTime>,
    /// The first failed stage and the seconds from the gate start to its end.
    pub first_failure: Option<(String, f64)>,
    /// Each test binary the gate started, `<package>/<kind>/<name>`, and its seconds, slowest
    /// first.
    pub binaries: Vec<(String, f64)>,
}

/// The table row name of a child label: the fetch, the CLI build, clippy, the workspace
/// compile and run, discovery, and one row per QA area. Format checks fold into one `fmt` row.
fn stage_name(label: &str) -> String {
    match label {
        "fetch locked dependencies" => "fetch".into(),
        "build rdy-cli" => "CLI build".into(),
        "build" => "build".into(),
        "env probe" => "env probe".into(),
        "fresh check" => "fresh check".into(),
        "workspace compile" => "workspace compile".into(),
        "workspace tests" => "workspace run".into(),
        "discover rdy-qa test binaries" => "QA discovery".into(),
        "workspace members" => "fmt".into(),
        l if l.starts_with("fmt ") => "fmt".into(),
        "rdy-qa unit tests" => "QA lib".into(),
        // each binary of the pool of four: their sum, not wall time
        l if l.starts_with("workspace ") => "workspace binaries (sum)".into(),
        l => l
            .strip_prefix("rdy-qa ")
            .map_or(l.to_string(), |a| format!("QA {a}")),
    }
}

impl Timing {
    /// The timing of a run from its child records, in the order they ran. Records of one
    /// stage name add up.
    pub fn from_records(records: &[StageRecord], queue_secs: Option<f64>) -> Timing {
        let mut stages: Vec<StageTime> = vec![];
        let mut first_failure: Option<(String, f64)> = None;
        for r in records {
            let name = stage_name(&r.label);
            if !r.ok && first_failure.is_none() {
                first_failure = Some((name.clone(), r.ended_at));
            }
            match stages.iter_mut().find(|s| s.stage == name) {
                Some(s) => {
                    s.secs += r.secs;
                    s.ok &= r.ok;
                }
                None => stages.push(StageTime {
                    stage: name,
                    secs: r.secs,
                    ok: r.ok,
                }),
            }
        }
        Timing {
            queue_secs,
            stages,
            first_failure,
            binaries: vec![],
        }
    }

    /// The `## Timing` section: `| stage | seconds | result |` rows (result `ok` or `failed`, never PASS or FAIL, so the gate script's failure grep skips them), one per stage, then a
    /// `first failure at` row (seconds since the gate start, and the stage; `-` when none
    /// failed). A `queue` row comes first when the wait is known. Empty when nothing was timed.
    pub fn markdown(&self) -> String {
        if self.stages.is_empty() {
            return String::new();
        }
        let mut s = String::from("\n## Timing\n\n| Stage | Seconds | Result |\n|---|---|---|\n");
        if let Some(q) = self.queue_secs {
            let _ = writeln!(s, "| queue | {q:.1} | - |");
        }
        for t in &self.stages {
            let _ = writeln!(
                s,
                "| {} | {:.1} | {} |",
                t.stage,
                t.secs,
                if t.ok { "ok" } else { "failed" }
            );
        }
        match &self.first_failure {
            Some((stage, at)) => {
                let _ = writeln!(s, "| first failure at | {at:.1} | {stage} |");
            }
            None => {
                let _ = writeln!(s, "| first failure at | - | - |");
            }
        }
        if !self.binaries.is_empty() {
            s.push_str("\n### Slowest test binaries\n\n| Binary | Seconds |\n|---|---|\n");
            for (key, secs) in self.binaries.iter().take(20) {
                let _ = writeln!(s, "| {key} | {secs:.1} |");
            }
        }
        s
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub revision: String,
    pub dirty: bool,
    pub machine: String,
    pub mode: String,
    pub duration_secs: f64,
    pub pass: bool,
    pub gates: Vec<Gate>,
    pub areas: Vec<Area>,
    /// Perf verdicts; empty when the tier was skipped or failed to run.
    pub perf: Vec<Verdict>,
    /// What happened to perf: skipped, recorded a baseline, compared, or why it failed.
    pub perf_note: String,
    pub failing_seeds: Vec<String>,
    /// Observations that do not affect the verdict (baseline drift, a failed listing).
    pub notes: Vec<String>,
    pub guarded: BTreeMap<String, BTreeSet<String>>,
    /// Tests this OS does not compile (`platform::exclusions`), as `<file>: <test>`. They are
    /// neither ignored nor deep-only tests.
    pub os_excluded: Vec<String>,
    /// Where the time went, per stage; empty when nothing was timed.
    pub timing: Timing,
    /// The keys (`<package>/<kind>/<name>`) of the test binaries that ran and failed: what
    /// `--retry-failed` runs again.
    pub failed_binaries: Vec<String>,
}

/// The M3 gate's required witnesses that another area proves, not the swarm (rulings task-8
/// finding 1 and task-10 finding 1): (witness, test file under `tests/`, test). The swarm has one
/// person in one daemon and checks only the implicit org profile, so these paths are proven by
/// the named area test, which the gate's area run executes. They are never swarm counts: the
/// report lists each one with `AREA_PROVEN_NOTE`.
pub const AREA_PROVEN_WITNESSES: [(&str, &str, &str); 6] = [
    (
        "refused wrong-role answer",
        "authority/authority_routes.rs",
        "mg5_roles_route_and_enforce_the_same_person",
    ),
    (
        "public blocked check",
        "publication/publication_m3.rs",
        "mg6_profile_outputs_keep_selected_canaries_and_no_excluded_canary",
    ),
    (
        "org warning",
        "publication/publication_m3.rs",
        "mg6_check_matches_visible_refs_and_reports_hidden_links",
    ),
    (
        "hidden-link-only pass",
        "publication/publication_m3.rs",
        "mg6_profile_outputs_keep_selected_canaries_and_no_excluded_canary",
    ),
    (
        "dropped outside decision citation",
        "publication/publication_m3.rs",
        "mg6_check_matches_visible_refs_and_reports_hidden_links",
    ),
    (
        "excluded canary scan",
        "publication/publication_m3.rs",
        "mg6_profile_outputs_keep_selected_canaries_and_no_excluded_canary",
    ),
];

/// What the report says of each `AREA_PROVEN_WITNESSES` row.
pub const AREA_PROVEN_NOTE: &str = "area-proven; not exercised under swarm concurrency";

/// Lines of proptest output that name a minimal failing input.
pub fn failing_seeds(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|l| l.contains("minimal failing input"))
        .map(|l| l.trim().to_string())
        .collect()
}

/// What the perf table's tail column is.
pub const TAIL_NOTE: &str = "p95 is the run at index floor(0.95 x runs) in sorted order (the slowest run when there are 20 runs or fewer). A spec target stated as p99 is checked against this column.";

/// The rule the perf verdicts apply (FW-PF3 D-PACK3), printed under the perf table.
pub const PERF_RULE_NOTE: &str = "Rule (FW-PF3, D-PACK3): a row with a spec target fails when its median is at least 2x its baseline, or when the class baseline lacks it; a spec ceiling fails on p95 in every mode; a row with no spec target or a proposed target is recorded and never fails on its time. On a machine class with no baseline nothing passes.";

/// A perf row's Delta cell: the change from the baseline median and the ratio, or `-` with no
/// baseline.
fn delta_cell(v: &Verdict) -> String {
    match (v.delta_pct, v.baseline_ms) {
        (Some(d), Some(b)) => format!("{d:+.0}% ({:.2}x)", v.median_ms / b),
        _ => "-".into(),
    }
}

fn mark(pass: bool) -> &'static str {
    if pass { "PASS" } else { "FAIL" }
}

pub fn markdown(r: &Report) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# rdy QA gate: {}\n", mark(r.pass));
    let _ = writeln!(
        s,
        "- revision: {}{}",
        r.revision,
        if r.dirty { " (dirty)" } else { "" }
    );
    let _ = writeln!(s, "- machine: {}", r.machine);
    let _ = writeln!(s, "- mode: {}", r.mode);
    let _ = writeln!(s, "- duration: {:.1} s", r.duration_secs);
    let _ = writeln!(s, "- verdict: **{}**\n", mark(r.pass));

    let _ = writeln!(
        s,
        "## Build gates\n\n| Step | Result | Detail |\n|---|---|---|"
    );
    for g in &r.gates {
        let _ = writeln!(s, "| {} | {} | {} |", g.name, gate_result(g), g.detail);
    }

    let _ = writeln!(
        s,
        "\n## Areas\n\n| Area | Result | Passed | Failed | Ignored | Skipped |\n|---|---|---|---|---|---|"
    );
    for a in &r.areas {
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} | {} |",
            a.name,
            mark(area_ok(a)),
            a.passed,
            a.failed,
            a.ignored,
            a.skipped
        );
    }
    if r.areas.iter().any(|a| !a.binaries.is_empty()) {
        let _ = writeln!(
            s,
            "\n## Test binaries\n\n| Binary | Area | State | Exit | Executed | Passed | Failed | Ignored | Skipped | Deep-only |\n|---|---|---|---|---|---|---|---|---|---|"
        );
        for a in &r.areas {
            for b in &a.binaries {
                let _ = writeln!(
                    s,
                    "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                    b.name,
                    a.name,
                    b.state().label(),
                    b.exit,
                    b.executed,
                    b.passed,
                    b.failed,
                    b.ignored,
                    b.skipped,
                    b.deep_excluded
                );
            }
        }
    }
    for a in r.areas.iter().filter(|a| !a.skip_lines.is_empty()) {
        let _ = writeln!(s, "\nSkipped in `{}`:", a.name);
        for l in &a.skip_lines {
            let _ = writeln!(s, "- {l}");
        }
    }
    for a in r.areas.iter().filter(|a| !a.deep_lines.is_empty()) {
        let _ = writeln!(
            s,
            "\nDeep-only in `{}` (left out of a standard run):",
            a.name
        );
        for l in &a.deep_lines {
            let _ = writeln!(s, "- {l}");
        }
    }
    for a in &r.areas {
        let bad: Vec<&BinaryRun> = a
            .binaries
            .iter()
            .filter(|b| matches!(b.state(), BinaryState::Unexecuted | BinaryState::Missing))
            .collect();
        if !bad.is_empty() {
            let _ = writeln!(s, "\nNot executed in `{}`:", a.name);
            for b in bad {
                let _ = writeln!(s, "- `{}`: {}", b.name, b.state().label());
            }
        }
    }
    for a in r.areas.iter().filter(|a| !a.failures.is_empty() || !a.ok) {
        let _ = writeln!(s, "\nFailing in `{}`:", a.name);
        if a.failures.is_empty() {
            let _ = writeln!(
                s,
                "- (the test binary failed without naming a test; see its output)"
            );
        }
        s += &failure_lines(&a.failures, &a.panics);
    }
    let ws_failures: Vec<BinaryFailure> = r
        .gates
        .iter()
        .flat_map(|g| g.failures.iter().cloned())
        .collect();
    s += &binary_failure_sections(&ws_failures, "");

    let _ = writeln!(
        s,
        "\n## OS exclusions\n\nTests this OS does not compile (`#[cfg(unix)]` gates, listed in `platform::exclusions`). They are not ignored tests, not deep-only tests and not prerequisite skips.\n\n{} excluded.",
        r.os_excluded.len()
    );
    for t in &r.os_excluded {
        let _ = writeln!(s, "- {t}");
    }

    let _ = writeln!(s, "\n## Perf\n\n{}\n", r.perf_note);
    if !r.perf.is_empty() {
        let _ = writeln!(
            s,
            "| Op | Median ms | p95 ms | Runs | Baseline ms | Delta | Result | Spec target |\n|---|---|---|---|---|---|---|---|"
        );
        for v in &r.perf {
            let _ = writeln!(
                s,
                "| {} | {:.3} | {:.3} | {} | {} | {} | {} | {} |",
                v.op,
                v.median_ms,
                v.p95_ms,
                v.runs,
                v.baseline_ms.map_or("-".into(), |b| format!("{b:.3}")),
                delta_cell(v),
                v.status.label(),
                v.spec_target.as_deref().unwrap_or("-")
            );
        }
        let n = |st: Status| r.perf.iter().filter(|v| v.status == st).count();
        let _ = writeln!(
            s,
            "\n{TAIL_NOTE}\n\n{} pass, {} recorded, {} unbaselined, {} not compared, {} regressed, {} over a ceiling.",
            n(Status::Pass),
            n(Status::Recorded),
            n(Status::Unbaselined),
            n(Status::NotCompared),
            n(Status::Regressed),
            n(Status::OverCeiling),
        );
        let class = |v: &&Verdict| crate::perf::target_class(&v.op);
        let informational = r
            .perf
            .iter()
            .filter(|v| class(v).is_some_and(|c| c.informational()))
            .count();
        let unclassified = r.perf.iter().filter(|v| class(v).is_none()).count();
        let _ = writeln!(
            s,
            "\n{PERF_RULE_NOTE}\n\n{} targeted, {informational} with no spec target or a proposed target, {unclassified} unclassified.",
            r.perf.len() - informational - unclassified,
        );
    }

    if !r.notes.is_empty() {
        let _ = writeln!(s, "\n## Notes\n");
        for n in &r.notes {
            let _ = writeln!(s, "- {n}");
        }
    }

    let _ = writeln!(
        s,
        "\n## Area-proven witnesses\n\nThe named area test proves each of these, and this gate's area run executes it. They are not swarm counts.\n"
    );
    for (witness, file, test) in AREA_PROVEN_WITNESSES {
        let _ = writeln!(
            s,
            "- {witness}: `{test}` (tests/{file}): {AREA_PROVEN_NOTE}"
        );
    }

    let _ = writeln!(s, "\n## Failing seeds\n");
    if r.failing_seeds.is_empty() {
        let _ = writeln!(s, "None.");
    }
    for f in &r.failing_seeds {
        let _ = writeln!(s, "- `{f}`");
    }

    s.push_str(&r.timing.markdown());

    let _ = writeln!(s, "\n## Guarded defect ids\n");
    if r.guarded.is_empty() {
        let _ = writeln!(s, "None listed.");
    }
    for (area, ids) in &r.guarded {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let _ = writeln!(s, "- {}: {}", area, ids.join(", "));
    }
    s
}

/// The verdict: every gate passed, every area ran tests and passed, and perf is fine.
/// A failed binary with no named test, or an area that ran zero tests, is a failure.
pub fn overall(gates: &[Gate], areas: &[Area], perf_ok: bool) -> bool {
    gates.iter().all(|g| g.pass) && areas.iter().all(area_ok) && perf_ok
}

/// An area passes when its binaries exited zero, no test failed, it ran at least one test, and
/// every one of its binaries executed. A binary that is empty, all ignored, all skipped at run
/// time, or missing fails its area even beside a populated sibling.
pub fn area_ok(a: &Area) -> bool {
    a.ok && a.failed == 0
        && a.passed + a.failed + a.ignored > 0
        && a.binaries
            .iter()
            .all(|b| b.state() == BinaryState::Executed)
}

/// True when a parsed test run saw no tests at all (a build that "passed" but ran nothing).
pub fn ran_nothing(run: &TestRun) -> bool {
    run.passed + run.failed + run.ignored == 0
}

/// The last `n` non-empty lines of `out`, for a failed gate's detail.
pub fn tail(out: &str, n: usize) -> String {
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Parses the baseline file text. An error means the file is unusable and must not be
/// rewritten.
pub fn parse_baselines(text: &str) -> Result<BTreeMap<String, Baseline>, String> {
    #[derive(serde::Deserialize)]
    struct File {
        classes: BTreeMap<String, Baseline>,
    }
    serde_json::from_str::<File>(text)
        .map(|f| f.classes)
        .map_err(|e| e.to_string())
}

/// Ops measured but absent from the baseline, and baseline ops no longer measured.
pub fn baseline_drift(base: &Baseline, measured: &[Measure]) -> Vec<String> {
    let mut notes = vec![];
    for m in measured.iter().filter(|m| !base.ops.contains_key(&m.op)) {
        notes.push(format!(
            "perf op `{}` is measured but not in the baseline",
            m.op
        ));
    }
    for op in base
        .ops
        .keys()
        .filter(|o| !measured.iter().any(|m| &m.op == *o))
    {
        notes.push(format!("baseline op `{op}` is no longer measured"));
    }
    notes
}

/// One `AREA_PROVEN_WITNESSES` row as the JSON report writes it.
#[derive(Serialize)]
struct AreaProven {
    witness: &'static str,
    test: &'static str,
    file: String,
    note: &'static str,
}

/// The JSON report: the report's fields, then the `AREA_PROVEN_WITNESSES` rows as `area_proven`.
#[derive(Serialize)]
struct JsonReport<'a> {
    #[serde(flatten)]
    report: &'a Report,
    /// `PASS` or `FAIL`; a retry (`--retry-failed`) writes `PASS (retried: <names>)`.
    verdict: &'static str,
    area_proven: Vec<AreaProven>,
}

pub fn json(r: &Report) -> String {
    let area_proven = AREA_PROVEN_WITNESSES
        .iter()
        .map(|(witness, file, test)| AreaProven {
            witness,
            test,
            file: format!("tests/{file}"),
            note: AREA_PROVEN_NOTE,
        })
        .collect();
    serde_json::to_string_pretty(&JsonReport {
        report: r,
        verdict: mark(r.pass),
        area_proven,
    })
    .expect("report serializes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn area_of_keeps_render_quality_whole() {
        assert_eq!(area_of("render_quality"), "render_quality");
        assert_eq!(area_of("render"), "render");
    }

    #[test]
    fn only_narrows_the_run_and_perf_is_an_area() {
        let files: Vec<String> = ["cli", "engine", "engine_read", "mcp"]
            .map(String::from)
            .to_vec();
        let all = plan(None, &files, false).unwrap();
        assert_eq!(
            all,
            Plan {
                checks: true,
                files: files.clone(),
                lib: true,
                perf: true,
                guarded: true,
            }
        );
        assert!(!plan(None, &files, true).unwrap().perf, "--skip-perf");
        let engine = plan(Some("engine"), &files, false).unwrap();
        assert_eq!(engine.files, vec!["engine", "engine_read"]);
        assert!(engine.checks && engine.lib && engine.perf);
        // `--only perf`: the build and the perf tier, nothing else
        assert_eq!(
            plan(Some("perf"), &files, false).unwrap(),
            Plan {
                checks: false,
                files: vec![],
                lib: false,
                perf: true,
                guarded: false,
            }
        );
        assert!(
            plan(Some("perf"), &files, true).is_err(),
            "would run nothing"
        );
        let e = plan(Some("nope"), &files, false).unwrap_err();
        assert!(e.contains("perf") && e.contains("engine"), "{e}");
    }

    #[test]
    fn parses_cargo_test_output() {
        let out = "running 3 tests\ntest a ... ok\ntest b ... FAILED\ntest c ... ignored\n\ntest result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out\n\nrunning 2 tests\ntest d ... ok\ntest e ... ok\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let r = parse_cargo_test(out);
        assert_eq!((r.passed, r.failed, r.ignored), (3, 1, 1));
        assert_eq!(r.failures, vec!["b".to_string()]);
    }

    const CHILD_OK: &str = "running 1 test\ntest child ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";

    /// A parent harness of `n` tests whose one failing test printed `inner` in its captured block.
    fn parent_with_inner(inner: &str) -> String {
        format!(
            "running 2 tests\ntest p ... FAILED\ntest q ... ok\n\nfailures:\n\n---- p stdout ----\n{inner}thread 'p' panicked at x.rs:1:1:\nboom\n\nfailures:\n    p\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
        )
    }

    #[test]
    fn rr1_a_child_summary_in_a_captured_block_is_not_counted() {
        let r = parse_cargo_test(&parent_with_inner(CHILD_OK));
        assert_eq!((r.passed, r.failed, r.ignored), (1, 1, 0));
        assert_eq!(r.failures, vec!["p".to_string()]);
        assert_eq!(r.completed, vec!["q".to_string()]);
    }

    #[test]
    fn rr2_a_child_summary_after_a_nocapture_row_is_not_counted() {
        let out = "running 2 tests\ntest p ... running 1 test\ntest child ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\nok\ntest q ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let r = parse_cargo_test(out);
        assert_eq!((r.passed, r.failed, r.ignored), (2, 0, 0));
        assert!(r.failures.is_empty());
        assert_eq!(r.completed, vec!["q".to_string()]);
    }

    #[test]
    fn rr2b_a_child_summary_between_outer_rows_is_not_counted() {
        let out = "running 3 tests\ntest a ... ok\n\nrunning 1 test\ntest c ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.00s\n\ntest b ... ok\ntest d ... ignored\n\ntest result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n";
        let r = parse_cargo_test(out);
        assert_eq!((r.passed, r.failed, r.ignored), (2, 0, 1));
        assert_eq!(r.completed, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn rr3_a_child_with_ignored_and_failing_rows_does_not_move_the_counts() {
        let inner = "running 3 tests\ntest c1 ... ok\ntest c2 ... ignored\ntest c3 ... FAILED\n\nfailures:\n\n---- c3 stdout ----\nthread 'c3' panicked at c.rs:1:1:\ninner\n\nfailures:\n    c3\n\ntest result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out\n";
        let r = parse_cargo_test(&parent_with_inner(inner));
        assert_eq!((r.passed, r.failed, r.ignored), (1, 1, 0));
        // a child's failing row is never discarded
        assert!(r.failures.contains(&"p".to_string()), "{:?}", r.failures);
        assert!(r.failures.contains(&"c3".to_string()), "{:?}", r.failures);
    }

    #[test]
    fn rr4_a_child_with_the_parents_test_count_is_still_not_counted() {
        let inner = "running 2 tests\ntest c1 ... ok\ntest c2 ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let r = parse_cargo_test(&parent_with_inner(inner));
        assert_eq!((r.passed, r.failed, r.ignored), (1, 1, 0));
    }

    #[test]
    fn rr5_several_binaries_each_count_once() {
        let out = format!(
            "running 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n\n{CHILD_OK}\nrunning 2 tests\ntest x ... ignored\ntest y ... ok\n\ntest result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n"
        );
        let r = parse_cargo_test(&out);
        assert_eq!((r.passed, r.failed, r.ignored), (3, 0, 1));
    }

    #[test]
    fn rr6_a_truncated_parent_never_takes_its_childs_pass() {
        let out = format!(
            "running 2 tests\ntest p ... FAILED\n\nfailures:\n\n---- p stdout ----\n{CHILD_OK}thread 'p' panicked at x.rs:1:1:\nboom\n"
        );
        let r = parse_cargo_test(&out);
        assert_eq!((r.passed, r.failed, r.ignored), (0, 0, 0));
        assert_eq!(r.failures, vec!["p".to_string()]);
        assert_eq!(r.executed(), 0);
    }

    #[test]
    fn rr7_a_named_binary_start_closes_a_truncated_binary() {
        let both = "running 3 tests\ntest a ... ok\n     Running tests/b.rs (target/debug/deps/b-1)\nrunning 1 test\ntest b ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        assert_eq!(parse_cargo_test(both).passed, 1);
    }

    #[test]
    fn rr8_a_nonzero_exit_keeps_the_outer_failure_and_executed_counts() {
        let run = parse_cargo_test(&parent_with_inner(CHILD_OK));
        let mut areas = Vec::new();
        add_run_with_exit(&mut areas, "io", false, "exit 101", run);
        let b = &areas[0].binaries[0];
        assert_eq!((b.passed, b.failed, b.executed), (1, 1, 1));
        assert_eq!(areas[0].passed, 1);
        assert!(!area_ok(&areas[0]));
    }

    #[test]
    fn collects_guarded_ids_per_area() {
        let list = "     Running tests/engine/main.rs (target/release/deps/engine-abc)\nengine_write::ord1_append_after_a_tie: test\nengine::plain_test: test\n     Running tests/engine_read/main.rs (target/release/deps/engine_read-abd)\nengine_search::xr1_x: test\n     Running tests/render_quality/main.rs (target/release/deps/render_quality-def)\nrender_quality_pages::rq1_x: test\n     Running unittests src/lib.rs (target/release/deps/rdy_qa-0)\nreport::tests::tlay1_x: test\n";
        let g = guarded_ids(list);
        // Both engine binaries are the one `engine` area.
        assert_eq!(g["engine"], ["ord1".to_string(), "xr1".to_string()].into());
        assert_eq!(g["render_quality"], ["rq1".to_string()].into());
        assert_eq!(g.len(), 2, "unit tests are not an area: {g:?}");
    }

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let p = d.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        d
    }

    #[test]
    fn tlay1_the_real_tree_has_no_layout_problem() {
        let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        assert_eq!(layout_problems(&tests), Vec::<String>::new());
        assert!(test_areas(&tests).contains(&"engine".to_string()));
        assert!(test_areas(&tests).contains(&"render_quality".to_string()));
    }

    #[test]
    fn tlay1_only_engine_runs_both_engine_binaries() {
        // The engine area is two binaries so that one test edit rebuilds half of it.
        // `--only engine` still means all of it (R-2).
        let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let areas = test_areas(&tests);
        let engine = plan(Some("engine"), &areas, true).unwrap();
        assert_eq!(engine.files, vec!["engine", "engine_read"]);
        // The report has one `engine` row with both binaries' counts (R-2: the report's areas).
        let mut rows = vec![];
        let run = |passed, failed, ignored, failures: &[&str]| TestRun {
            passed,
            failed,
            ignored,
            failures: failures.iter().map(|f| f.to_string()).collect(),
            ..TestRun::default()
        };
        add_run(&mut rows, "engine", true, run(134, 0, 0, &[]));
        add_run(
            &mut rows,
            "engine_read",
            false,
            run(147, 1, 1, &["engine_search::x"]),
        );
        add_run(&mut rows, "lib", true, run(47, 0, 9, &[]));
        let rows: Vec<_> = rows
            .iter()
            .map(|a| {
                (
                    a.name.as_str(),
                    a.passed,
                    a.failed,
                    a.ignored,
                    a.ok,
                    a.failures.clone(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "engine",
                    281,
                    1,
                    1,
                    false,
                    vec!["engine_search::x".to_string()]
                ),
                ("lib", 47, 0, 9, true, vec![]),
            ]
        );
    }

    #[test]
    fn tlay1_a_file_without_its_mod_line_is_named() {
        let d = tree(&[
            ("engine/main.rs", "//! doc\nmod engine_a;\n"),
            ("engine/engine_a.rs", ""),
            ("engine/engine_b.rs", ""),
        ]);
        let p = layout_problems(d.path());
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("engine/engine_b.rs"), "{p:?}");
    }

    #[test]
    fn tlay1_support_holds_helpers_and_no_tests() {
        let ok = tree(&[
            ("cli/main.rs", "mod cli_a;\n"),
            ("cli/cli_a.rs", ""),
            ("support/hub.rs", "pub fn hub() {}\n"),
        ]);
        assert_eq!(layout_problems(ok.path()), Vec::<String>::new());
        let bad = tree(&[("support/hub.rs", "#[test]\nfn t() {}\n")]);
        let p = layout_problems(bad.path());
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("support/hub.rs holds a test"), "{p:?}");
    }

    #[test]
    fn tlay1_a_mod_line_without_its_file_is_named() {
        let d = tree(&[
            ("engine/main.rs", "mod engine_a;\nmod engine_gone;\n"),
            ("engine/engine_a.rs", ""),
        ]);
        let p = layout_problems(d.path());
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("engine_gone"), "{p:?}");
    }

    #[test]
    fn tlay1_a_file_listed_twice_is_named() {
        let d = tree(&[
            ("engine/main.rs", "mod engine_a;\nmod engine_a;\n"),
            ("engine/engine_a.rs", ""),
        ]);
        let p = layout_problems(d.path());
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("engine_a"), "{p:?}");
    }

    #[test]
    fn tlay1_a_top_level_test_file_and_an_area_without_main_are_named() {
        let d = tree(&[("wc_new.rs", ""), ("gate/gate_alts.rs", "")]);
        let p = layout_problems(d.path());
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p.iter().any(|x| x.contains("wc_new.rs")), "{p:?}");
        assert!(p.iter().any(|x| x.contains("gate/")), "{p:?}");
    }

    #[test]
    fn tlay1_a_data_directory_is_not_an_area() {
        let d = tree(&[
            ("golden/site/index.html", "<html>"),
            ("model/main.rs", "mod model;\n"),
            ("model/model.rs", ""),
        ]);
        assert_eq!(layout_problems(d.path()), Vec::<String>::new());
        assert_eq!(test_areas(d.path()), vec!["model".to_string()]);
    }

    fn area(ok: bool, passed: usize, failed: usize) -> Area {
        Area {
            name: "a".into(),
            passed,
            failed,
            ok,
            ..Area::default()
        }
    }

    fn gate(pass: bool) -> Gate {
        Gate::ran("g", pass, String::new())
    }

    #[test]
    fn the_verdict_fails_on_anything_wrong() {
        assert!(overall(&[gate(true)], &[area(true, 3, 0)], true));
        assert!(
            !overall(&[gate(false)], &[area(true, 3, 0)], true),
            "failed gate"
        );
        assert!(
            !overall(&[gate(true)], &[area(false, 3, 0)], true),
            "binary failed, no named test"
        );
        assert!(
            !overall(&[gate(true)], &[area(true, 0, 0)], true),
            "zero tests"
        );
        assert!(
            !overall(&[gate(true)], &[area(true, 3, 1)], true),
            "failed test"
        );
        assert!(
            !overall(&[gate(true)], &[area(true, 3, 0)], false),
            "perf failure"
        );
    }

    #[test]
    fn an_unparseable_baseline_is_an_error_and_a_good_one_parses() {
        assert!(parse_baselines("{ not json").is_err());
        assert!(parse_baselines("{}").is_err());
        assert!(parse_baselines("{\"classes\": {}}").unwrap().is_empty());
    }

    #[test]
    fn drift_names_added_and_removed_ops() {
        let m = |op: &str| Measure {
            op: op.into(),
            median_ms: 1.0,
            p95_ms: 1.0,
            runs: 1,
        };
        let base = Baseline {
            machine: "x".into(),
            ops: [
                ("old".to_string(), m("old")),
                ("same".to_string(), m("same")),
            ]
            .into(),
        };
        let d = baseline_drift(&base, &[m("same"), m("new")]);
        assert_eq!(d.len(), 2);
        assert!(d[0].contains("`new`") && d[1].contains("`old`"));
    }

    #[test]
    fn msw6_a_full_run_with_no_test_areas_is_an_error() {
        assert!(
            plan(None, &[], false).is_err(),
            "a full gate with no area binary must not run"
        );
        assert!(plan(None, &[], true).is_err());
        assert!(
            plan(Some("perf"), &[], false).is_ok(),
            "--only perf needs no area"
        );
        let d = tempfile::tempdir().unwrap();
        let gone = d.path().join("missing");
        assert!(
            !layout_problems(&gone).is_empty(),
            "an unreadable tests dir is a layout problem"
        );
    }

    #[test]
    fn msw6_an_underscored_area_dir_is_its_own_area() {
        let files: Vec<String> = ["engine", "engine_read", "entity", "entity_search"]
            .map(String::from)
            .to_vec();
        assert_eq!(area_of("entity_search"), "entity_search");
        assert_eq!(
            area_of("engine_read"),
            "engine",
            "the two engine binaries are one area"
        );
        assert_eq!(area_of("render_quality"), "render_quality");
        assert_eq!(
            plan(Some("entity_search"), &files, true).unwrap().files,
            vec!["entity_search"]
        );
        assert_eq!(
            plan(Some("entity"), &files, true).unwrap().files,
            vec!["entity"]
        );
        assert_eq!(
            plan(Some("engine"), &files, true).unwrap().files,
            vec!["engine", "engine_read"]
        );
    }

    #[test]
    fn msw6_a_failing_test_keeps_its_panic_message() {
        let out = "test a::b ... FAILED\n\nfailures:\n\n---- a::b stdout ----\n\nthread 'a::b' panicked at crates/x.rs:3:5:\nassertion failed: boom\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\nfailures:\n    a::b\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let run = parse_cargo_test(out);
        assert_eq!(run.failures, vec!["a::b".to_string()]);
        assert_eq!(
            run.panics.get("a::b").map(String::as_str),
            Some(
                "thread 'a::b' panicked at crates/x.rs:3:5:\nassertion failed: boom\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n"
            )
        );
    }

    #[test]
    fn msw6_a_panic_line_with_a_thread_id_reaches_the_report() {
        // rustc 1.99 prints the thread id; a spawned worker's panic comes first and follows the
        // test's own
        let out = "test kill2_x ... FAILED\n\nfailures:\n\n---- kill2_x stdout ----\nthread '<unnamed>' (4242) panicked at crates/w.rs:9:1:\nworker failed\nthread 'kill2_x' (4241) panicked at crates/t.rs:2:2:\njoin failed\n\nfailures:\n    kill2_x\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let run = parse_cargo_test(out);
        assert_eq!(
            run.panics.get("kill2_x").map(String::as_str),
            Some(
                "thread 'kill2_x' (4241) panicked at crates/t.rs:2:2:\njoin failed\n\n[first panic of this test]\nthread '<unnamed>' (4242) panicked at crates/w.rs:9:1:\nworker failed"
            )
        );
        let long = format!(
            "test a ... FAILED\n---- a stdout ----\nthread 'a' panicked at x.rs:1:1:\n{}\n",
            "y".repeat(400)
        );
        assert_eq!(
            parse_cargo_test(&long).panics["a"],
            format!("thread 'a' panicked at x.rs:1:1:\n{}", "y".repeat(400)),
            "the old 300-character cut is gone"
        );
        let mut areas = vec![];
        add_run(&mut areas, "daemon", false, run);
        let r = Report {
            revision: "r".into(),
            dirty: false,
            machine: "m".into(),
            mode: "full".into(),
            duration_secs: 0.0,
            pass: false,
            gates: vec![],
            areas,
            perf: vec![],
            perf_note: String::new(),
            failing_seeds: vec![],
            notes: vec![],
            guarded: BTreeMap::new(),
            os_excluded: Vec::new(),
            timing: Timing::default(),
            failed_binaries: vec![],
        };
        assert!(
            markdown(&r).contains(
                "- `kill2_x`\n\n        thread 'kill2_x' (4241) panicked at crates/t.rs:2:2:\n        join failed\n        \n        [first panic of this test]\n        thread '<unnamed>' (4242) panicked at crates/w.rs:9:1:\n        worker failed\n\n"
            ),
            "{}",
            markdown(&r)
        );
    }

    #[test]
    fn report_has_timing_rows() {
        let rec = |label: &str, secs: f64, ok: bool, ended_at: f64| StageRecord {
            label: label.into(),
            secs,
            ok,
            ended_at,
        };
        let t = Timing::from_records(
            &[
                rec("fetch locked dependencies", 2.0, true, 2.0),
                rec("clippy", 30.5, false, 33.0),
                rec("rdy-qa engine", 10.0, true, 43.0),
            ],
            None,
        );
        let mut r = report_of(vec![]);
        r.timing = t;
        let md = markdown(&r);
        let rows: Vec<&str> = md
            .split("## Timing")
            .nth(1)
            .expect("a Timing section")
            .lines()
            .filter(|l| l.starts_with("| ") && !l.starts_with("| Stage"))
            .collect();
        assert_eq!(
            rows,
            [
                "| fetch | 2.0 | ok |",
                "| clippy | 30.5 | failed |",
                "| QA engine | 10.0 | ok |",
                "| first failure at | 33.0 | clippy |",
            ]
        );
        let q = Timing::from_records(&[rec("build rdy-cli", 1.0, true, 1.0)], Some(5.0));
        assert!(
            q.markdown()
                .contains("| queue | 5.0 | - |\n| CLI build | 1.0 | ok |")
        );
        assert!(!markdown(&report_of(vec![])).contains("## Timing"));
    }

    /// A `Report` holding one area, for the rendering pins.
    fn report_of(areas: Vec<Area>) -> Report {
        Report {
            revision: "r".into(),
            dirty: false,
            machine: "m".into(),
            mode: "full".into(),
            duration_secs: 0.0,
            pass: false,
            gates: vec![],
            areas,
            perf: vec![],
            perf_note: String::new(),
            failing_seeds: vec![],
            notes: vec![],
            guarded: BTreeMap::new(),
            os_excluded: Vec::new(),
            timing: Timing::default(),
            failed_binaries: vec![],
        }
    }

    /// Cargo output of one failing test `t` whose panic body is `body`, with 4 passed and
    /// 2 ignored tests besides.
    fn one_failure(body: &str) -> String {
        format!(
            "test t ... FAILED\n\nfailures:\n\n---- t stdout ----\nthread 't' panicked at x.rs:1:1:\n{body}\nfailures:\n    t\n\ntest result: FAILED. 4 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out\n"
        )
    }

    const PANIC_HEAD: &str = "thread 't' panicked at x.rs:1:1:";
    const TRUNCATED: &str = "[panic text truncated]";

    #[test]
    fn plx3_report_keeps_multiline_assertions_per_failed_test() {
        let skip = crate::skip::skip_line("s::skipped", "no tool");
        let out = [
            "running 3 tests".to_string(),
            "test a::first ... FAILED".to_string(),
            "test b::ok ... ok".to_string(),
            skip,
            "test c::second ... FAILED".to_string(),
            String::new(),
            "failures:".to_string(),
            String::new(),
            "---- a::first stdout ----".to_string(),
            // a worker thread panics first, with numeric thread ids
            "thread '<unnamed>' (11) panicked at crates/w.rs:9:1:".to_string(),
            "assertion `left == right` failed: worker".to_string(),
            "  left: 1".to_string(),
            " right: 2".to_string(),
            "thread 'a::first' (10) panicked at crates/t.rs:2:2:".to_string(),
            "called `Result::unwrap()` on an `Err` value".to_string(),
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace"
                .to_string(),
            String::new(),
            "---- c::second stdout ----".to_string(),
            // the older header without a thread id
            "thread 'c::second' panicked at crates/u.rs:5:5:".to_string(),
            "assertion `left == right` failed: second".to_string(),
            "  left: \"x\"".to_string(),
            " right: \"y\"".to_string(),
            String::new(),
            "failures:".to_string(),
            "    a::first".to_string(),
            "    c::second".to_string(),
            String::new(),
            "test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out"
                .to_string(),
        ];
        let first = "thread 'a::first' (10) panicked at crates/t.rs:2:2:\ncalled `Result::unwrap()` on an `Err` value\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n[first panic of this test]\nthread '<unnamed>' (11) panicked at crates/w.rs:9:1:\nassertion `left == right` failed: worker\n  left: 1\n right: 2";
        let second = "thread 'c::second' panicked at crates/u.rs:5:5:\nassertion `left == right` failed: second\n  left: \"x\"\n right: \"y\"\n";
        // CRLF line ends, the last line without any end
        let crlf = out.join("\r\n");
        for text in [out.join("\n"), crlf] {
            let run = parse_cargo_test(&text);
            assert_eq!((run.passed, run.failed, run.ignored), (1, 2, 0));
            assert_eq!(run.skipped, vec!["s::skipped: no tool".to_string()]);
            assert_eq!(
                run.failures,
                vec!["a::first".to_string(), "c::second".to_string()]
            );
            assert_eq!(run.panics.len(), 2, "{:?}", run.panics);
            assert_eq!(run.panics["a::first"], first);
            assert_eq!(run.panics["c::second"], second);
        }
        // the input ends inside the panic: flushed at the end of input, no line end
        let cut = "test c ... FAILED\n---- c stdout ----\nthread 'c' panicked at x.rs:1:1:\nassertion failed: eof";
        let run = parse_cargo_test(cut);
        assert_eq!(
            run.panics["c"],
            "thread 'c' panicked at x.rs:1:1:\nassertion failed: eof"
        );
        // a panic of a test that did not fail is not kept
        let passing = "test p ... ok\n---- p stdout ----\nthread 'p' panicked at x.rs:1:1:\nexpected\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let run = parse_cargo_test(passing);
        assert!(run.panics.is_empty(), "{:?}", run.panics);
        assert_eq!((run.passed, run.failed), (1, 0));
    }

    #[test]
    fn plx3_report_bounds_panic_text_without_losing_counts() {
        let counts = |run: &TestRun| (run.passed, run.failed, run.ignored, run.failures.len());
        let want_counts = (4, 1, 2, 1);
        let lines = |n: usize| {
            (1..n)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // 39 and 40 lines (header included) are kept whole
        for n in [39, 40] {
            let run = parse_cargo_test(&one_failure(&lines(n)));
            let p = &run.panics["t"];
            assert_eq!(p.split('\n').count(), n);
            assert_eq!(*p, format!("{PANIC_HEAD}\n{}", lines(n)));
            assert_eq!(counts(&run), want_counts);
        }
        // 41 lines: 39 kept, then the marker as the 40th line; nothing after the marker. A later
        // panic on the test's thread is the failing one: it leads, and the long first panic
        // takes the rest of the 40 lines
        let run = parse_cargo_test(&one_failure(&format!(
            "{}\nthread 't' panicked at y.rs:2:2:\nSECOND PANIC",
            lines(60)
        )));
        let p = &run.panics["t"];
        assert_eq!(p.split('\n').count(), PANIC_LINES, "{p}");
        let later = "thread 't' panicked at y.rs:2:2:";
        assert_eq!(
            *p,
            format!(
                "{later}\nSECOND PANIC\n[first panic of this test]\n{PANIC_HEAD}\n{}\n{TRUNCATED}",
                lines(36)
            )
        );
        let want = format!("{PANIC_HEAD}\n{}\n{TRUNCATED}", lines(39));
        assert_eq!(counts(&run), want_counts);
        let run = parse_cargo_test(&one_failure(&lines(41)));
        assert_eq!(run.panics["t"], want);

        // bytes: the header line, a separator and one long body line
        let room = PANIC_BYTES - PANIC_HEAD.len() - 1;
        for (extra, cut) in [(room - 1, false), (room, false), (room + 1, true)] {
            let run = parse_cargo_test(&one_failure(&"y".repeat(extra)));
            let p = &run.panics["t"];
            assert_eq!(p.ends_with(TRUNCATED), cut, "{extra}");
            assert!(p.len() <= PANIC_BYTES && p.split('\n').count() <= PANIC_LINES);
            if !cut {
                assert_eq!(p.len(), PANIC_HEAD.len() + 1 + extra);
            } else {
                assert!(p.starts_with(&format!("{PANIC_HEAD}\nyyy")), "{extra}");
                assert_eq!(p.len(), PANIC_BYTES, "all the room is used");
            }
            assert_eq!(counts(&run), want_counts);
        }

        // a multibyte character on the cut: the text stays valid and inside the bound
        for pad in ["", "a"] {
            let body = format!("{pad}{}", "é".repeat(PANIC_BYTES));
            let run = parse_cargo_test(&one_failure(&body));
            let p = &run.panics["t"];
            assert!(p.len() <= PANIC_BYTES, "{}", p.len());
            let kept = p
                .strip_suffix(&format!("\n{TRUNCATED}"))
                .expect("the marker closes the excerpt");
            let body = kept.strip_prefix(&format!("{PANIC_HEAD}\n")).unwrap();
            assert!(body.starts_with(pad) && body[pad.len()..].chars().all(|c| c == 'é'));
            assert!(std::str::from_utf8(p.as_bytes()).is_ok());
            assert_eq!(counts(&run), want_counts);
        }

        // one line of 1 MiB: bounded, with the marker, and it leaves the later panic its room
        let huge = format!(
            "{}\nthread 't' panicked at y.rs:2:2:\nSECOND",
            "z".repeat(1 << 20)
        );
        let run = parse_cargo_test(&one_failure(&huge));
        let p = &run.panics["t"];
        assert!(p.len() <= PANIC_BYTES, "{}", p.len());
        let head = format!("{later}\nSECOND\n[first panic of this test]\n{PANIC_HEAD}\n");
        let z = PANIC_BYTES - head.len() - 1 - TRUNCATED.len();
        assert_eq!(*p, format!("{head}{}\n{TRUNCATED}", "z".repeat(z)));
        assert_eq!(p.matches("panicked at").count(), 2);
        assert_eq!(counts(&run), want_counts);
    }

    #[test]
    fn wx33h_the_workspace_step_runs_every_binary_and_counts_them() {
        // cargo stops at the first failing test binary without this flag, and the binaries after
        // it neither run nor count: Windows' `read_only` failures hid behind `client`'s
        // the gate builds once and starts every binary itself, so no binary's failure stops
        // another (cargo without `--no-fail-fast` stopped at the first failing one)
        assert_eq!(
            WORKSPACE_TEST_ARGS,
            [
                "test",
                "--workspace",
                "--profile",
                "gate",
                "--no-run",
                "--locked",
                "--message-format=json"
            ]
        );
        assert!(
            include_str!("gate_steps.rs").contains("cargo(&report::WORKSPACE_TEST_ARGS)"),
            "the gate builds with these arguments"
        );
        assert!(
            include_str!("bin/qa-gate.rs")
                .split_whitespace()
                .collect::<String>()
                .contains("run_areas_checked(&jobs,alone,BINARY_JOBS,heavy,heavy_cap,preflight"),
            "every test binary shares the one pool and runs"
        );
        // the pool beside the release preflight is the capped pool
        assert!(
            include_str!("gate_steps.rs")
                .split_whitespace()
                .collect::<String>()
                .contains("run_areas_capped(items,alone,jobs,heavy,cap,|item|{ifneeds(item)"),
            "the checked pool runs on the capped pool"
        );
        let out = "\
     Running tests/a.rs (target/debug/deps/a-1)
test a1 ... FAILED
test result: FAILED. 2 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.1s
error: test failed, to rerun pass `-p x --test a`
     Running tests/b.rs (target/debug/deps/b-1)
test b1 ... FAILED
test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s
error: test failed, to rerun pass `-p x --test b`
error: 2 targets failed:
    `-p x --test a`
    `-p x --test b`
";
        let run = parse_cargo_test(out);
        assert_eq!((run.passed, run.failed, run.ignored), (5, 2, 1));
        assert!(run.failures.iter().any(|f| f == "a1"), "{:?}", run.failures);
        assert!(run.failures.iter().any(|f| f == "b1"), "{:?}", run.failures);
    }

    #[test]
    fn plx3_workspace_failures_keep_their_panic_excerpt() {
        let mut out = String::from(
            "running 2 tests\ntest w::ok ... ok\ntest w::bad ... FAILED\n\nfailures:\n\n---- w::bad stdout ----\nthread 'w::bad' (7) panicked at crates/w.rs:4:9:\nassertion `left == right` failed\n  left: 1\n right: 2\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\nfailures:\n    w::bad\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
        );
        for i in 0..25 {
            out += &format!("filler {i}\n");
        }
        let run = parse_cargo_test(&out);
        assert_eq!(run.failures, vec!["w::bad".to_string()]);
        let detail = workspace_test_detail(false, &run, &out);
        let tail_text = tail(&out, 20);
        let want_excerpt = "- `w::bad`\n\n        thread 'w::bad' (7) panicked at crates/w.rs:4:9:\n        assertion `left == right` failed\n          left: 1\n         right: 2\n        note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n        \n\n";
        assert_eq!(
            detail,
            format!("1 passed, 1 failed, 0 ignored, 0 skipped\n\n{want_excerpt}{tail_text}")
        );
        assert!(!tail_text.contains("panicked at"));
        assert_eq!(detail.matches("panicked at").count(), 1);
        assert!(detail.find("panicked at").unwrap() < detail.find("filler 5").unwrap());
        // a passing step keeps its count line alone; an empty run keeps its note after the tail
        let ok = workspace_test_detail(true, &TestRun::default(), "");
        assert_eq!(
            ok,
            "0 passed, 0 failed, 0 ignored, 0 skipped (no tests ran)"
        );
        let none = workspace_test_detail(false, &TestRun::default(), "boom\n");
        assert_eq!(
            none,
            "0 passed, 0 failed, 0 ignored, 0 skipped\nboom (no tests ran)"
        );
    }

    #[test]
    fn plx3_markdown_and_json_keep_the_same_panic_excerpt() {
        // 44 body lines, one of them a Markdown fence: bounded and still under its name
        let mut body: Vec<String> = (1..45).map(|i| format!("  detail {i}")).collect();
        body[1] = "```".into();
        body[2] = "~~~ not a fence either".into();
        let out = one_failure(&body.join("\n"));
        let run = parse_cargo_test(&out);
        let excerpt = run.panics["t"].clone();
        assert_eq!(excerpt.split('\n').count(), PANIC_LINES);
        assert!(excerpt.ends_with(TRUNCATED) && excerpt.contains("\n```\n"));
        let mut areas = vec![];
        add_run(&mut areas, "daemon", false, run);
        let r = report_of(areas);
        let md = markdown(&r);
        let mut want = String::from("- `t`\n\n");
        for l in excerpt.split('\n') {
            want += &format!("        {l}\n");
        }
        want.push('\n');
        assert!(md.contains(&want), "{md}");
        // inside the excerpt every line is indented: a fence cannot close anything
        let start = md.find("- `t`\n").unwrap();
        let block = &md[start..start + want.len()];
        for l in block.lines().skip(1).filter(|l| !l.is_empty()) {
            assert!(l.starts_with("        "), "{l:?}");
        }
        assert!(
            md.lines().all(|l| l != "```" && !l.starts_with("```")),
            "{md}"
        );
        // the JSON holds the same bounded text under the same name
        let v: serde_json::Value = serde_json::from_str(&json(&r)).unwrap();
        assert_eq!(
            v["areas"][0]["panics"]["t"].as_str(),
            Some(excerpt.as_str())
        );
        assert!(excerpt.len() <= PANIC_BYTES);
        // a name with no excerpt stays alone; an unknown name draws nothing
        let none = failure_lines(&["x".to_string()], &BTreeMap::new());
        assert_eq!(none, "- `x`\n");
        assert_eq!(failure_lines(&[], &r.areas[0].panics), "");
    }

    #[test]
    fn hd6_the_perf_table_names_each_status_and_the_tail() {
        use crate::perf::{Measure, Mode, compare, not_compared};
        let mk = |op: &str| Measure {
            op: op.into(),
            median_ms: 1.0,
            p95_ms: 1.0,
            runs: 20,
        };
        // a targeted row: one with no spec target is recorded, not unbaselined (FW-PF3)
        let mut perf = compare(None, &[mk("last_changes_doc")], Mode::Compare);
        perf.extend(not_compared(&[mk("history_100")]));
        let r = Report {
            revision: "r".into(),
            dirty: false,
            machine: "m".into(),
            mode: "full".into(),
            duration_secs: 0.0,
            pass: false,
            gates: vec![],
            areas: vec![],
            perf,
            perf_note: String::new(),
            failing_seeds: vec![],
            notes: vec![],
            guarded: BTreeMap::new(),
            os_excluded: Vec::new(),
            timing: Timing::default(),
            failed_binaries: vec![],
        };
        let md = markdown(&r);
        assert!(
            md.contains("| last_changes_doc | 1.000 | 1.000 | 20 | - | - | UNBASELINED |"),
            "{md}"
        );
        assert!(
            md.contains("| history_100 | 1.000 | 1.000 | 20 | - | - | RECORDED, NOT COMPARED |"),
            "{md}"
        );
        assert!(md.contains(TAIL_NOTE), "{md}");
        assert!(
            md.contains(
                "0 pass, 0 recorded, 1 unbaselined, 1 not compared, 0 regressed, 0 over a ceiling."
            ),
            "{md}"
        );
    }

    #[test]
    fn hd6_b_the_tail_note_states_the_rule_the_code_uses() {
        // measure_timed takes index floor(0.95 * runs), capped at the last run. That is not the
        // nearest-rank rule (ceil(0.95 * runs)), so the note must not claim it.
        assert!(!TAIL_NOTE.contains("nearest"), "{TAIL_NOTE}");
        assert!(
            TAIL_NOTE.contains("index floor(0.95 x runs) in sorted order"),
            "{TAIL_NOTE}"
        );
        assert!(
            TAIL_NOTE.contains("the slowest run when there are 20 runs or fewer"),
            "{TAIL_NOTE}"
        );
        assert!(TAIL_NOTE.contains("p99"), "{TAIL_NOTE}");
    }

    #[test]
    fn hd10_skip_lines_are_counted_per_area() {
        let out = "running 2 tests\nRDY-QA-SKIP dia1_x: node is not installed\ntest dia1_x ... ok\n\
                   test other ... ok\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let run = parse_cargo_test(out);
        assert_eq!(
            run.skipped,
            vec!["dia1_x: node is not installed".to_string()]
        );
        let mut areas = vec![];
        add_run(&mut areas, "render", true, run);
        assert_eq!(areas[0].skipped, 1);
        let r = Report {
            revision: "r".into(),
            dirty: false,
            machine: "m".into(),
            mode: "full".into(),
            duration_secs: 0.0,
            pass: true,
            gates: vec![],
            areas,
            perf: vec![],
            perf_note: String::new(),
            failing_seeds: vec![],
            notes: vec![],
            guarded: BTreeMap::new(),
            os_excluded: Vec::new(),
            timing: Timing::default(),
            failed_binaries: vec![],
        };
        let md = markdown(&r);
        assert!(
            md.contains("| Passed | Failed | Ignored | Skipped |"),
            "{md}"
        );
        assert!(md.contains("| render | PASS | 2 | 0 | 0 | 1 |"), "{md}");
        assert!(
            md.contains("Skipped in `render`:\n- dia1_x: node is not installed\n"),
            "{md}"
        );
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail("a\n\nb\nc\n", 2), "b\nc");
    }

    #[test]
    fn hd12_ci_runs_the_fast_gate_as_a_user_with_node() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        // The release gate runs on our own machines (gate.yml); its Linux job stands for CI.
        let text =
            std::fs::read_to_string(root.join(".github/workflows/gate.yml")).expect("gate.yml");
        let toolchain = std::fs::read_to_string(root.join("rust-toolchain.toml")).unwrap();
        let ci: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text).unwrap();
        let steps = ci["jobs"]["linux"]["steps"]
            .as_sequence()
            .expect("jobs.linux.steps");
        let runs: Vec<&str> = steps.iter().filter_map(|s| s["run"].as_str()).collect();
        let uses: Vec<&str> = steps.iter().filter_map(|s| s["uses"].as_str()).collect();
        assert!(
            uses.iter().any(|u| u.starts_with("actions/setup-node@")),
            "{uses:?}"
        );
        assert!(
            runs.iter().any(|r| r.contains("test \"$(id -u)\" -ne 0")),
            "a non-root check: {runs:?}"
        );
        assert!(
            runs.iter()
                .any(|r| r.contains("cargo qa --tier release") && r.contains("--require-all")),
            "{runs:?}"
        );
        let channel = toolchain
            .lines()
            .find_map(|l| l.strip_prefix("channel = "))
            .unwrap()
            .trim_matches('"');
        assert!(
            runs.iter()
                .any(|r| r.contains(&format!("rustup toolchain install {channel}"))),
            "{runs:?}"
        );
        assert!(
            !text.contains("--deep") && !text.contains("--only perf"),
            "deep and perf stay off CI"
        );
    }

    /// The M3 gate's areas and the guard ids each must report (plan Task 10).
    const M3_AREAS: [(&str, &[&str]); 6] = [
        ("authority", &["mg5"]),
        ("publication", &["mg6"]),
        ("checks", &["mg9"]),
        ("gate", &["mg9"]),
        ("invariants", &["mg1"]),
        ("swarm", &["mg7", "mg8", "mg10"]),
    ];

    /// A `cargo test -- --list` listing of the real tree: each area binary's `Running` header,
    /// then a `<file>::<test>: test` line for each `#[test]` fn of its files.
    fn listing_of(tests: &Path) -> String {
        let mut out = String::new();
        for area in test_areas(tests) {
            let _ = writeln!(
                out,
                "     Running tests/{area}/main.rs (target/release/deps/{area}-0)"
            );
            for f in dir_paths(&tests.join(&area))
                .iter()
                .filter(|f| is_rs_file(f))
            {
                let stem = f.file_stem().unwrap().to_string_lossy().into_owned();
                let text = std::fs::read_to_string(f).unwrap();
                let mut test = false;
                for line in text.lines().map(str::trim) {
                    if line == "#[test]" {
                        test = true;
                    } else if test && let Some(rest) = line.strip_prefix("fn ") {
                        let name = rest.split('(').next().unwrap_or_default();
                        let _ = writeln!(out, "{stem}::{name}: test");
                        test = false;
                    }
                }
            }
        }
        out
    }

    /// Ruling task-10 finding 1: the gate report lists each area-proven witness on its own line,
    /// with the test that proves it and the stated gap, in Markdown and JSON, whatever the areas
    /// show, and never as a count.
    #[test]
    fn mg10_gate_report_states_each_area_proven_witness_gap() {
        let want = [
            "refused wrong-role answer",
            "public blocked check",
            // the swarm's org checks read `clear` on every fixed seed (task-10 fix round 1)
            "org warning",
            "hidden-link-only pass",
            "dropped outside decision citation",
            "excluded canary scan",
        ];
        for w in want {
            assert!(
                AREA_PROVEN_WITNESSES.iter().any(|(n, _, _)| *n == w),
                "{w} is not listed: {AREA_PROVEN_WITNESSES:?}"
            );
        }
        let r = report_of(vec![]);
        let md = markdown(&r);
        assert!(md.contains("\n## Area-proven witnesses\n"), "{md}");
        let js: serde_json::Value = serde_json::from_str(&json(&r)).unwrap();
        let rows = js["area_proven"].as_array().expect("an area_proven list");
        assert_eq!(rows.len(), AREA_PROVEN_WITNESSES.len());
        for ((witness, file, test), row) in AREA_PROVEN_WITNESSES.iter().zip(rows) {
            let line = format!("- {witness}: `{test}` (tests/{file}): {AREA_PROVEN_NOTE}");
            assert!(md.contains(&line), "{line} in {md}");
            assert_eq!(
                row,
                &serde_json::json!({
                    "witness": witness,
                    "test": test,
                    "file": format!("tests/{file}"),
                    "note": AREA_PROVEN_NOTE,
                }),
            );
        }
    }

    /// Plan Task 10: the gate report names each M3 area and its guards. On the real tree, the
    /// discovery finds the six M3 area binaries and the listing gives each its guard ids. On
    /// miniature area results, each area row keeps its exact passed, failed, ignored and skipped
    /// counts, its skip lines and its guard ids, in Markdown and JSON alike. A zero-test area, a
    /// failed perf process and an empty perf result (both `perf_ok = false` in `qa-gate`'s
    /// `perf_tier`) never read PASS.
    #[test]
    fn mg10_gate_reports_each_m3_area_and_guard() {
        let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let areas = test_areas(&tests);
        let guarded = guarded_ids(&listing_of(&tests));
        for (area, ids) in M3_AREAS {
            assert!(areas.iter().any(|a| a == area), "no {area} area: {areas:?}");
            for id in ids {
                assert!(
                    guarded.get(area).is_some_and(|g| g.contains(*id)),
                    "the {area} area lists no {id} guard: {:?}",
                    guarded.get(area)
                );
            }
        }
        assert_eq!(layout_problems(&tests), Vec::<String>::new());

        // miniature results: area k has k + 1 passed tests, k ignored and k % 3 skip lines
        let mut rows = vec![];
        let mut list = String::new();
        for (k, (area, ids)) in M3_AREAS.iter().enumerate() {
            let mut out = String::new();
            for s in 0..k % 3 {
                let _ = writeln!(
                    out,
                    "{}{}_s{s}: node is not installed",
                    crate::skip::SKIP_MARK,
                    ids[0]
                );
            }
            let _ = writeln!(
                out,
                "test result: ok. {} passed; 0 failed; {k} ignored; 0 measured; 0 filtered out",
                k + 1
            );
            add_run(&mut rows, area, true, parse_cargo_test(&out));
            let _ = writeln!(
                list,
                "     Running tests/{area}/main.rs (target/release/deps/{area}-0)"
            );
            for id in *ids {
                let _ = writeln!(list, "{area}_m3::{id}_holds: test");
            }
            let _ = writeln!(list, "{area}_m3::not_a_guard: test");
        }
        let mut r = report_of(rows.clone());
        r.guarded = guarded_ids(&list);
        r.pass = overall(&[], &rows, true);
        assert!(r.pass, "{rows:?}");
        let md = markdown(&r);
        let js: serde_json::Value = serde_json::from_str(&json(&r)).unwrap();
        for (k, (area, ids)) in M3_AREAS.iter().enumerate() {
            let row = format!("| {area} | PASS | {} | 0 | {k} | {} |", k + 1, k % 3);
            assert!(md.contains(&row), "{row} in {md}");
            let mut want: Vec<&str> = ids.to_vec();
            want.sort_unstable();
            let line = format!("- {area}: {}", want.join(", "));
            assert!(md.contains(&line), "{line} in {md}");
            let a = js["areas"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["name"] == *area)
                .unwrap();
            assert_eq!(
                (&a["passed"], &a["ignored"], &a["skipped"]),
                (
                    &serde_json::json!(k + 1),
                    &serde_json::json!(k),
                    &serde_json::json!(k % 3)
                ),
                "{area}"
            );
            assert_eq!(a["skip_lines"].as_array().unwrap().len(), k % 3, "{area}");
            assert_eq!(js["guarded"][*area], serde_json::json!(want), "{area}");
            if k % 3 > 0 {
                assert!(md.contains(&format!("Skipped in `{area}`:")), "{md}");
            }
        }

        // an area that ran nothing, a failed perf process and an empty perf result fail
        let mut empty = rows.clone();
        add_run(&mut empty, "authority_new", true, TestRun::default());
        assert!(!overall(&[], &empty, true), "a zero-test area");
        let mut r0 = report_of(empty.clone());
        r0.pass = overall(&[], &empty, true);
        let md0 = markdown(&r0);
        assert!(md0.starts_with("# rdy QA gate: FAIL"), "{md0}");
        assert!(
            md0.contains("| authority_new | FAIL | 0 | 0 | 0 | 0 |"),
            "{md0}"
        );
        for note in [
            "qa-perf exited with exit status: 1",
            "qa-perf measured nothing",
        ] {
            let mut rp = report_of(rows.clone());
            rp.perf_note = note.into();
            rp.pass = overall(&[], &rows, false);
            assert!(!rp.pass, "{note}");
            let mdp = markdown(&rp);
            assert!(mdp.starts_with("# rdy QA gate: FAIL"), "{mdp}");
            assert!(mdp.contains(&format!("## Perf\n\n{note}\n")), "{mdp}");
        }
    }

    // ---- Windows plan task 33: execution is counted, never assumed ----

    /// Libtest-shaped output with Windows line ends: `ok` tests, then skip lines on stderr.
    fn libtest(ok: &[&str], skips: &[String], ignored: usize, failed: &[&str]) -> String {
        let mut t = String::from("running tests\r\n");
        for n in ok {
            t += &format!("test {n} ... ok\r\n");
        }
        for n in failed {
            t += &format!("test {n} ... FAILED\r\n");
        }
        for i in 0..ignored {
            t += &format!("test ign::t{i} ... ignored\r\n");
        }
        for s in skips {
            t += &format!("{s}\r\n");
        }
        t += &format!(
            "\r\ntest result: {}. {} passed; {} failed; {ignored} ignored; 0 measured; 0 filtered out; finished in 0.10s\r\n",
            if failed.is_empty() { "ok" } else { "FAILED" },
            ok.len(),
            failed.len()
        );
        t
    }

    fn skip_rec(name: &str) -> String {
        crate::skip::skip_line(name, "node is not installed")
    }

    fn deep_rec(name: &str) -> String {
        crate::skip::skip_line_for(name, crate::skip::Why::DeepOnly, "runs in a deep gate only")
    }

    fn run_of(text: &str) -> TestRun {
        parse_cargo_test(text)
    }

    fn only_state(areas: &[Area], binary: &str) -> BinaryState {
        areas
            .iter()
            .flat_map(|a| &a.binaries)
            .find(|b| b.name == binary)
            .unwrap()
            .state()
    }

    #[test]
    fn wx33_missing_windows_area_fails() {
        let expected: Vec<String> = ["cli", "daemon", "engine", "engine_read"]
            .map(String::from)
            .to_vec();
        let found: Vec<String> = ["cli", "daemon", "engine"].map(String::from).to_vec();
        let problems = missing_binaries(&expected, &found);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("`engine_read`"), "{problems:?}");
        assert!(missing_binaries(&expected, &expected).is_empty());

        let ok_run = run_of(&libtest(&["m::a", "m::b"], &[], 0, &[]));
        let mut areas = vec![];
        add_run(&mut areas, "cli", true, ok_run.clone());
        add_run(&mut areas, "engine", true, ok_run);
        assert!(overall(&[gate(true)], &areas, true));
        add_missing(&mut areas, "daemon");
        assert_eq!(only_state(&areas, "daemon"), BinaryState::Missing);
        let verdict = overall(&[gate(true)], &areas, true);
        assert!(!verdict, "a missing area fails the report");
        assert_eq!(exit_code(verdict), 1, "and the gate exits non-zero");
        assert_eq!(exit_code(true), 0);
        let md = markdown(&report_of(areas));
        assert!(md.contains("Not executed in `daemon`:"), "{md}");
        assert!(
            md.contains("| daemon | daemon | missing | not run |"),
            "{md}"
        );
    }

    #[test]
    fn wx33_prerequisites_and_os_exclusions_are_separate() {
        let text = libtest(
            &["m::a", "m::needs_node", "m::deep_one"],
            &[skip_rec("needs_node"), deep_rec("deep_one")],
            2,
            &[],
        );
        let mut areas = vec![];
        add_run(&mut areas, "render", true, run_of(&text));
        let a = &areas[0];
        assert_eq!((a.skipped, a.deep_excluded, a.ignored), (1, 1, 2));
        let mut r = report_of(areas);
        r.os_excluded = vec!["crates/x/tests/u.rs: u1_unix_only".into()];
        let md = markdown(&r);
        let skipped = md.split("Skipped in `render`").nth(1).unwrap();
        assert!(skipped.contains("needs_node"), "{md}");
        assert!(md.contains("Deep-only in `render`"), "{md}");
        assert!(md.contains("1 excluded."), "{md}");
        let os = md.split("## OS exclusions").nth(1).unwrap();
        let os = os.split("## Perf").next().unwrap();
        assert!(
            os.contains("u1_unix_only") && !os.contains("needs_node"),
            "{os}"
        );
        assert!(!os.contains("deep_one"), "{os}");
        let js: serde_json::Value = serde_json::from_str(&json(&r)).unwrap();
        assert_eq!(js["os_excluded"].as_array().unwrap().len(), 1);
        assert_eq!(js["areas"][0]["skipped"], 1);
        assert_eq!(js["areas"][0]["deep_excluded"], 1);
        // a missing prerequisite still fails a test when every prerequisite is required
        assert!(crate::skip::fails(crate::skip::Why::Prerequisite, true));
        // the manifest is the source on Windows; other systems compile every test
        assert_eq!(os_excluded().is_empty(), !cfg!(windows));
        if cfg!(windows) {
            assert_eq!(os_excluded().len(), crate::platform::exclusions::count());
        }
    }

    #[test]
    fn wx33_failure_and_skip_counts_survive_child_output() {
        let text = libtest(
            &["m::a", "m::b", "m::skips"],
            &[skip_rec("skips"), skip_rec("skips"), deep_rec("d")],
            1,
            &["m::bad"],
        );
        let run = run_of(&text);
        assert_eq!((run.passed, run.failed, run.ignored), (3, 1, 1));
        assert_eq!(run.failures, ["m::bad"]);
        assert_eq!(run.skipped.len(), 1, "a duplicate record counts once");
        assert_eq!(run.deep_excluded.len(), 1);
        assert_eq!(run.completed, ["m::a", "m::b", "m::skips"]);
        assert_eq!(run.executed(), 2);
        // a failed test is executed, and it still fails the gate
        let mut areas = vec![];
        add_run_with_exit(&mut areas, "cli", false, "exit 101", run);
        assert_eq!(only_state(&areas, "cli"), BinaryState::Failed);
        assert!(!overall(&[gate(true)], &areas, true));
        assert_eq!(areas[0].binaries[0].exit, "exit 101");
        // a flood of output keeps the end, where the counts are
        let mut flood = "test m::x ... ok\r\n".repeat(5000);
        flood += &text;
        let (kept, dropped) =
            crate::gate_steps::read_tail(std::io::Cursor::new(flood.clone()), 4096);
        assert!(dropped > 0 && kept.len() == 4096);
        let tail = String::from_utf8_lossy(&kept).into_owned();
        let run = run_of(&tail);
        assert_eq!((run.passed, run.failed), (3, 1));
        assert_eq!(run.skipped.len(), 1);
    }

    /// Found by the native run (fix round 2): a test that runs its own binary as a crashing child
    /// (`io_follower::mh8_*`, `--nocapture --test-threads=1`) leaves the start of a line,
    /// `test <child> ... `, with no result. The next test's result is then appended to that
    /// partial line. The report named the child, which passed, as a failing test and lost the
    /// real name.
    #[test]
    fn wx33_a_partial_start_line_never_renames_the_next_result() {
        let text = "running 3 tests\n\
                    test m::a ... ok\n\
                    test io_follower::mh8_child ... test io_load::dl6_real ... FAILED\n\
                    test io_follower::other ... test io_load::fine ... ok\n\
                    \nfailures:\n\n---- io_load::dl6_real stdout ----\n\
                    thread 'io_load::dl6_real' panicked at x.rs:1:1:\nboom\n\n\
                    failures:\n    io_load::dl6_real\n\n\
                    test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let run = run_of(text);
        assert_eq!(run.failures, ["io_load::dl6_real"]);
        assert_eq!(run.completed, ["m::a", "io_load::fine"]);
        assert!(run.panics.contains_key("io_load::dl6_real"));
        assert_eq!((run.passed, run.failed), (2, 1));
    }

    /// The `--list` output of a binary with the tests `names`, a benchmark and the summary.
    fn listing(names: &[&str]) -> String {
        let tests: String = names.iter().map(|n| format!("{n}: test\n")).collect();
        format!(
            "{tests}m::speed: benchmark\n\n{} tests, 1 benchmarks\n",
            names.len()
        )
    }

    #[test]
    fn unfinished_tests_takes_every_result_row_form() {
        for row in [
            "test m::a ... ok",
            "test m::a ... FAILED",
            "test m::a ... ignored",
            "test m::a ... ignored, needs a disk ... and time",
            "test m::a - should panic ... ok",
            "test m::a - should panic ... ignored, later",
            "test m::child ... test m::a ... ok",
        ] {
            let got = unfinished_tests(&listing(&["m::a", "m::child"]), &format!("{row}\r\n"));
            // the child of a partial line has no result of its own
            assert_eq!(got.tests, [("m::child".to_string(), false)], "{row}");
            assert_eq!(got.listed, 2, "{row}");
        }
    }

    #[test]
    fn unfinished_tests_marks_the_slow_ones_and_keeps_list_order() {
        // with one test thread libtest writes the name first, and the 60-second line follows it
        let output = "running 4 tests\n\
                      test m::a has been running for over 60 seconds\n\
                      test m::b ... ok\n\
                      test m::d - should panic ... test m::d has been running for over 60 seconds\n\
                      test m::c ... ";
        let got = unfinished_tests(&listing(&["m::a", "m::b", "m::c", "m::d"]), output);
        assert_eq!(got.listed, 4);
        assert_eq!(
            got.tests,
            [
                ("m::a".to_string(), true),
                ("m::c".to_string(), false),
                ("m::d".to_string(), true),
            ]
        );
        // a slow test that then finished is not unfinished
        let got = unfinished_tests(
            &listing(&["m::a"]),
            "test m::a has been running for over 60 seconds\ntest m::a ... ok\n",
        );
        assert_eq!((got.listed, got.tests.len()), (1, 0));
    }

    #[test]
    fn unfinished_tests_is_empty_when_every_listed_test_has_a_result() {
        let got = unfinished_tests(
            &listing(&["m::a", "m::b"]),
            "test m::b ... FAILED\ntest m::a ... ok\n",
        );
        assert_eq!((got.listed, got.tests.len()), (2, 0));
        assert_eq!(unfinished_tests("", "test m::a ... ok\n").listed, 0);
    }

    #[test]
    fn wx33_all_ignored_is_unexecuted() {
        let run = run_of(&libtest(&[], &[], 7, &[]));
        assert_eq!((run.passed, run.ignored, run.executed()), (0, 7, 0));
        let mut areas = vec![];
        add_run(&mut areas, "wc", true, run);
        assert_eq!(only_state(&areas, "wc"), BinaryState::Unexecuted);
        assert!(!area_ok(&areas[0]));
        let verdict = overall(&[gate(true)], &areas, true);
        assert!(!verdict);
        assert_eq!(exit_code(verdict), 1);
        let empty = run_of(&libtest(&[], &[], 0, &[]));
        let mut areas = vec![];
        add_run(&mut areas, "wc", true, empty);
        assert_eq!(only_state(&areas, "wc"), BinaryState::Unexecuted);
        assert!(!area_ok(&areas[0]));
    }

    #[test]
    fn wx33_all_runtime_skipped_is_unexecuted() {
        let text = libtest(
            &["m::a", "m::b", "other::b2"],
            &[skip_rec("a"), skip_rec("b"), skip_rec("b2")],
            0,
            &[],
        );
        let run = run_of(&text);
        assert_eq!((run.passed, run.skipped.len(), run.executed()), (3, 3, 0));
        let mut areas = vec![];
        add_run(&mut areas, "render", true, run);
        assert_eq!(only_state(&areas, "render"), BinaryState::Unexecuted);
        assert!(!area_ok(&areas[0]));
        // one test that really ran is enough
        let text = libtest(&["m::a", "m::b"], &[skip_rec("a")], 0, &[]);
        let mut areas = vec![];
        add_run(&mut areas, "render", true, run_of(&text));
        assert_eq!(only_state(&areas, "render"), BinaryState::Executed);
        assert!(area_ok(&areas[0]));
        // a skip line for a test that did not complete earns no deduction
        let text = libtest(&["m::a"], &[skip_rec("elsewhere")], 0, &[]);
        assert_eq!(run_of(&text).executed(), 1);
        // a name that only ends the same way is another test
        let text = libtest(&["m::xa"], &[skip_rec("a")], 0, &[]);
        assert_eq!(run_of(&text).executed(), 1);
    }

    #[test]
    fn wx33_empty_engine_read_cannot_hide_in_engine() {
        let full = run_of(&libtest(&["m::a", "m::b", "m::c"], &[], 0, &[]));
        let empty = run_of(&libtest(&[], &[], 0, &[]));
        let mut areas = vec![];
        add_run(&mut areas, "engine", true, full.clone());
        add_run(&mut areas, "engine_read", true, empty);
        assert_eq!(areas.len(), 1, "one engine row");
        assert_eq!(areas[0].passed, 3);
        assert_eq!(areas[0].binaries.len(), 2);
        assert_eq!(only_state(&areas, "engine_read"), BinaryState::Unexecuted);
        assert!(
            !area_ok(&areas[0]),
            "a populated engine does not cover engine_read"
        );
        assert!(!overall(&[gate(true)], &areas, true));
        // engine_read missing altogether
        let mut areas = vec![];
        add_run(&mut areas, "engine", true, full.clone());
        add_missing(&mut areas, "engine_read");
        assert!(!area_ok(&areas[0]));
        // engine_read all skipped
        let mut areas = vec![];
        add_run(&mut areas, "engine", true, full.clone());
        let skipped = run_of(&libtest(&["m::a"], &[skip_rec("a")], 0, &[]));
        add_run(&mut areas, "engine_read", true, skipped);
        assert!(!area_ok(&areas[0]));
        // both populated
        let mut areas = vec![];
        add_run(&mut areas, "engine", true, full.clone());
        add_run(&mut areas, "engine_read", true, full);
        assert!(area_ok(&areas[0]));
    }

    /// The `cli` and `io` areas are two binaries each: `cli_extra` reports as `cli` and `io_more`
    /// as `io`, as `engine_read` reports as `engine`. `--only cli` and `--only io` still run the
    /// whole original area, `cli_more` stays an area of its own, and the split adds no area.
    #[test]
    fn r700g_split_only_keeps_both_halves() {
        assert_eq!(area_of("cli_extra"), "cli");
        assert_eq!(area_of("io_more"), "io");
        assert_eq!(area_of("cli_more"), "cli_more");
        let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let binaries = test_areas(&tests);
        for b in ["cli", "cli_extra", "cli_more", "io", "io_more"] {
            assert!(binaries.contains(&b.to_string()), "{b}: {binaries:?}");
        }
        assert_eq!(
            plan(Some("cli"), &binaries, true).unwrap().files,
            ["cli", "cli_extra"]
        );
        assert_eq!(
            plan(Some("io"), &binaries, true).unwrap().files,
            ["io", "io_more"]
        );
        assert_eq!(
            plan(Some("cli_more"), &binaries, true).unwrap().files,
            ["cli_more"]
        );
        // a half is no area of its own
        for half in ["cli_extra", "io_more"] {
            let e = plan(Some(half), &binaries, true).unwrap_err();
            assert!(e.starts_with(&format!("unknown area `{half}`")), "{e}");
        }
        // the areas are the ones before the split: no binary but the two halves reports under
        // another name than its own, besides `engine_read`
        let renamed: Vec<&str> = binaries
            .iter()
            .map(String::as_str)
            .filter(|b| area_of(b) != *b)
            .collect();
        assert_eq!(renamed, ["cli_extra", "engine_read", "io_more"]);
        // one row per area, with both binaries' counts and evidence
        let run = |passed| TestRun {
            passed,
            ..TestRun::default()
        };
        let mut rows = vec![];
        add_run(&mut rows, "cli", true, run(116));
        add_run(&mut rows, "cli_extra", true, run(115));
        add_run(&mut rows, "cli_more", true, run(229));
        add_run(&mut rows, "io", true, run(130));
        add_run(&mut rows, "io_more", true, run(131));
        let got: Vec<(&str, usize, usize)> = rows
            .iter()
            .map(|a| (a.name.as_str(), a.passed, a.binaries.len()))
            .collect();
        assert_eq!(got, [("cli", 231, 2), ("cli_more", 229, 1), ("io", 261, 2)]);
        // an empty or missing half fails its area, as an empty engine_read fails engine
        let full = run_of(&libtest(&["m::a"], &[], 0, &[]));
        let empty = run_of(&libtest(&[], &[], 0, &[]));
        for half in ["cli_extra", "io_more"] {
            let whole = area_of(half);
            let mut areas = vec![];
            add_run(&mut areas, whole, true, full.clone());
            add_run(&mut areas, half, true, empty.clone());
            assert_eq!(areas.len(), 1);
            assert!(!area_ok(&areas[0]), "{half}");
            let mut areas = vec![];
            add_run(&mut areas, whole, true, full.clone());
            add_missing(&mut areas, half);
            assert!(!area_ok(&areas[0]), "{half}");
        }
        // the guarded ids of a half are its area's
        let list = "     Running tests/cli_extra/main.rs (target/gate/deps/cli_extra-1)\ncli_dump::dd1_x: test\n     Running tests/io_more/main.rs (target/gate/deps/io_more-2)\nio_dump::dl1_x: test\n";
        let g = guarded_ids(list);
        assert_eq!(g["cli"], ["dd1".to_string()].into());
        assert_eq!(g["io"], ["dl1".to_string()].into());
        assert_eq!(g.len(), 2);
    }

    #[test]
    fn wx33_deep_exclusions_do_not_inflate_execution() {
        let text = libtest(
            &["m::real1", "m::real2", "m::d1", "m::d2", "m::d3"],
            &[
                deep_rec("d1"),
                deep_rec("d2"),
                deep_rec("d3"),
                deep_rec("d3"),
            ],
            0,
            &[],
        );
        let run = run_of(&text);
        assert_eq!(
            (run.passed, run.deep_excluded.len(), run.skipped.len()),
            (5, 3, 0)
        );
        assert_eq!(run.executed(), 2, "three deep exclusions earn nothing");
        let mut areas = vec![];
        add_run(&mut areas, "daemon", true, run);
        assert_eq!(only_state(&areas, "daemon"), BinaryState::Executed);
        assert_eq!((areas[0].skipped, areas[0].deep_excluded), (0, 3));
        assert!(area_ok(&areas[0]));
        let md = markdown(&report_of(areas));
        assert!(md.contains("Deep-only in `daemon`"), "{md}");
        assert!(!md.contains("Skipped in `daemon`"), "{md}");
        // a binary of nothing but deep tests executed nothing in a standard run
        let text = libtest(&["m::d1"], &[deep_rec("d1")], 0, &[]);
        let mut areas = vec![];
        add_run(&mut areas, "daemon", true, run_of(&text));
        assert_eq!(only_state(&areas, "daemon"), BinaryState::Unexecuted);
        assert!(!area_ok(&areas[0]));
    }

    /// Cargo output of a workspace test binary with two failing tests and their panics.
    fn two_failures() -> String {
        "running 3 tests\ntest w::ok ... ok\ntest w::first ... FAILED\ntest w::second ... FAILED\n\nfailures:\n\n---- w::first stdout ----\nthread 'w::first' (7) panicked at crates/w.rs:4:9:\nfirst panic text\n\n---- w::second stdout ----\nthread 'w::second' (8) panicked at crates/w.rs:9:1:\nsecond panic text\n\nfailures:\n    w::first\n    w::second\n\ntest result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n"
            .to_string()
    }

    const FIRST_MARK: &str = "[first panic of this test]";

    /// Cargo output of one failing test `name` whose captured block is `block`.
    fn one_block(name: &str, block: &str) -> String {
        format!(
            "running 1 test\ntest {name} ... FAILED\n\nfailures:\n\n---- {name} stdout ----\n{block}\nfailures:\n    {name}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
        )
    }

    /// A panic on `thread`: its header, then `body`.
    fn panic_on(thread: &str, body: &str) -> String {
        format!("thread '{thread}' (7) panicked at x.rs:1:1:\n{body}")
    }

    #[test]
    fn r7821_the_report_shows_the_panic_that_failed_the_test() {
        // a test that kills its server: two caught panics on worker threads, then its own
        let name = "swarm_sim::nb10_kill_and_reconnect";
        let caught = |id: u32| {
            format!(
                "thread '<unnamed>' ({id}) panicked at crates/rdy-qa/src/mcp.rs:1947:9:\nthe server closed its input ({id})\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace"
            )
        };
        let head = format!("thread '{name}' (3) panicked at crates/rdy-qa/tests/swarm.rs:4460:17:");
        let detail: String = (1..60).map(|i| format!("\n  entry {i}")).collect();
        let block = format!(
            "\n{}\n\n{}\n\n{head}\nthe entry of agent 2 never landed{detail}",
            caught(1),
            caught(2)
        );
        let run = parse_cargo_test(&one_block(name, &block));
        let kept = run.panics[name].clone();
        assert!(kept.starts_with(&format!("{head}\n")), "{kept}");
        assert!(kept.contains("never landed"), "{kept}");
        // the caught panic that printed first follows the marker; the middle one is dropped
        let (own, first) = kept
            .split_once(&format!("\n{FIRST_MARK}\n"))
            .expect("the marker line");
        assert_eq!(first, format!("{}\n", caught(1)));
        assert!(!kept.contains("(2)"), "{kept}");
        // the own panic has all the room that the short first panic leaves
        assert!(own.ends_with(&format!("\n{TRUNCATED}")), "{own}");
        assert_eq!(kept.split('\n').count(), PANIC_LINES, "{kept}");
        assert!(kept.len() <= PANIC_BYTES);

        let failures = binary_failures("rdy-qa/test/swarm", &run, "");
        assert_eq!(failures[0].panic.as_deref(), Some(kept.as_str()));
        let mut want = format!("- `{name}`\n\n");
        for l in kept.split('\n') {
            want += &format!("        {l}\n");
        }
        let sections = binary_failure_sections(&failures, "");
        assert!(sections.contains(&want), "{sections}");
        let mut areas = vec![];
        add_run(&mut areas, "swarm", false, run);
        let r = report_of(areas);
        let md = markdown(&r);
        assert!(md.contains(&want), "{md}");
        let v: serde_json::Value = serde_json::from_str(&json(&r)).unwrap();
        assert_eq!(v["areas"][0]["panics"][name].as_str(), Some(kept.as_str()));
    }

    #[test]
    fn r7821_the_failing_panic_is_chosen_and_both_panics_fit() {
        let kept = |block: &[String]| {
            parse_cargo_test(&one_block("t", &block.join("\n"))).panics["t"].clone()
        };
        let both = |failing: &str, first: &str| format!("{failing}\n{FIRST_MARK}\n{first}");
        let own = panic_on("t", "own");
        let early = panic_on("<unnamed>", "early");
        let late = panic_on("<unnamed>", "late");
        // a caught panic after the test's own panic does not win
        assert_eq!(kept(&[own.clone(), late.clone()]), own);
        assert_eq!(
            kept(&[early.clone(), own.clone(), late.clone()]),
            both(&own, &early)
        );
        // the last panic on the test's thread wins
        let again = panic_on("t", "again");
        assert_eq!(
            kept(&[own.clone(), late.clone(), again.clone(), late.clone()]),
            both(&again, &own)
        );
        // no panic on the test's thread: the last one wins
        let main = panic_on("main", "main");
        assert_eq!(
            kept(&[early.clone(), late.clone(), main.clone()]),
            both(&main, &early)
        );
        // a thread whose name only starts with the test's is another thread
        let other = panic_on("t2", "other");
        assert_eq!(kept(&[own.clone(), other]), own);

        // two long panics: each keeps about half of the room, by lines and by bytes
        let tall = |thread: &str| {
            let body: Vec<String> = (1..100).map(|i| format!("{thread} {i}")).collect();
            panic_on(thread, &body.join("\n"))
        };
        let wide = |thread: &str, pad: &str| {
            panic_on(thread, &format!("{pad}{}", "é".repeat(PANIC_BYTES)))
        };
        let check = |text: &str| {
            assert!(text.len() <= PANIC_BYTES, "{}", text.len());
            assert!(text.split('\n').count() <= PANIC_LINES, "{text}");
            let (failing, first) = text
                .split_once(&format!("\n{FIRST_MARK}\n"))
                .expect("the marker line");
            assert!(failing.starts_with("thread 't' "), "{failing}");
            assert!(first.starts_with("thread '<unnamed>' "), "{first}");
            (failing.to_string(), first.to_string())
        };
        let cut = format!("\n{TRUNCATED}");

        let text = kept(&[tall("<unnamed>"), tall("t")]);
        let (failing, first) = check(&text);
        assert!(failing.ends_with(&cut) && first.ends_with(&cut), "{text}");
        assert_eq!(text.split('\n').count(), PANIC_LINES);
        assert_eq!(failing.split('\n').count(), 20);
        assert_eq!(first.split('\n').count(), 19);

        for pad in ["", "a"] {
            let text = kept(&[wide("<unnamed>", pad), wide("t", pad)]);
            let (failing, first) = check(&text);
            assert!(failing.ends_with(&cut) && first.ends_with(&cut));
            for part in [&failing, &first] {
                assert!(part.len() > PANIC_BYTES / 2 - 64, "{}", part.len());
                assert!(part.contains('é'));
            }
            // a cut on a char boundary may leave a byte or two over
            assert!(text.len() > PANIC_BYTES - 8, "{}", text.len());
        }

        // a short panic stays whole, and the long one takes the rest
        let short_first = panic_on("<unnamed>", "early");
        for long in [tall("t"), wide("t", "")] {
            let (failing, first) = check(&kept(&[short_first.clone(), long]));
            assert_eq!(first, short_first);
            assert!(failing.ends_with(&cut));
        }
        for long in [tall("<unnamed>"), wide("<unnamed>", "")] {
            let text = kept(&[long, own.clone()]);
            let (failing, first) = check(&text);
            assert_eq!(failing, own);
            assert!(first.ends_with(&cut));
            assert!(
                text.split('\n').count() == PANIC_LINES || text.len() > PANIC_BYTES - 8,
                "{text}"
            );
        }

        // bytes that the first panic, cut by lines, leaves free go back to the failing panic
        let tiny_then_wide = format!(
            "{}{}\n{}",
            panic_on("<unnamed>", "r"),
            "\nr".repeat(37),
            "w".repeat(PANIC_BYTES)
        );
        let text = kept(&[tiny_then_wide, wide("t", "")]);
        check(&text);
        assert!(text.len() > PANIC_BYTES - 8, "{}", text.len());
    }

    #[test]
    fn r59024_a_failed_workspace_binary_names_its_tests_and_panics() {
        let run = parse_cargo_test(&two_failures());
        let failures = binary_failures("rdy-daemon/test/windows_lifecycle", &run, "");
        assert_eq!(failures.len(), 2);
        let mut r = report_of(vec![]);
        let mut g = Gate::ran("cargo test --workspace --exclude rdy-qa", false, "x".into());
        g.failures = failures;
        r.gates.push(g);
        let md = markdown(&r);
        assert!(
            md.contains("\nFailing in `rdy-daemon/test/windows_lifecycle`:\n- `w::first`\n\n        thread 'w::first' (7) panicked at crates/w.rs:4:9:\n        first panic text\n"),
            "{md}"
        );
        assert!(
            md.contains("- `w::second`\n\n        thread 'w::second' (8) panicked at crates/w.rs:9:1:\n        second panic text\n"),
            "{md}"
        );
        let v: serde_json::Value = serde_json::from_str(&json(&r)).unwrap();
        let list = &v["gates"][0]["failures"];
        assert_eq!(list.as_array().unwrap().len(), 2, "{list}");
        assert_eq!(list[0]["binary"], "rdy-daemon/test/windows_lifecycle");
        assert_eq!(list[0]["test"], "w::first");
        assert_eq!(
            list[0]["panic"],
            "thread 'w::first' (7) panicked at crates/w.rs:4:9:\nfirst panic text\n"
        );
        assert_eq!(list[1]["test"], "w::second");
        // a row without failures has no `failures` key
        let ok = serde_json::to_value(Gate::ran("g", true, String::new())).unwrap();
        assert!(ok.get("failures").is_none(), "{ok}");
    }

    #[test]
    fn r59024_a_workspace_binary_that_crashed_keeps_its_stderr_tail() {
        let run = parse_cargo_test("running 1 test\n");
        let stderr: String = (1..=30).map(|i| format!("stderr line {i}\n")).collect();
        let failures = binary_failures("rdy-store/test/sync", &run, &stderr);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].test, None);
        let mut r = report_of(vec![]);
        let mut g = Gate::ran("cargo test --workspace --exclude rdy-qa", false, "x".into());
        g.failures = failures;
        r.gates.push(g);
        let md = markdown(&r);
        let at = md.find("\nFailing in `rdy-store/test/sync`:\n").expect(&md);
        let section = &md[at..];
        assert!(
            section.contains("- (the test binary failed without naming a test; see its output)"),
            "{md}"
        );
        assert!(section.contains("        stderr line 30\n"), "{md}");
        assert!(section.contains("        stderr line 11\n"), "{md}");
        assert!(
            !section.contains("stderr line 10\n"),
            "last 20 lines only: {md}"
        );
        let v: serde_json::Value = serde_json::from_str(&json(&r)).unwrap();
        let f = &v["gates"][0]["failures"][0];
        assert_eq!(f["binary"], "rdy-store/test/sync");
        assert!(f["test"].is_null(), "{f}");
        assert!(f["panic"].as_str().unwrap().ends_with("stderr line 30"));
    }
}
