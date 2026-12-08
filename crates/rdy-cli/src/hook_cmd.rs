//! `rdy hook` (FW-HOOK D-NNQ0A, D-GHR0Y; FW-L3 D-54CKQ refined by D-DC5D1; first edit adapter
//! D-KG0V6): the command-line twin of `rdy_hook`, and the two host entry points the installed
//! hooks call.
//!
//! - `rdy hook check --kind <code|edit> --input <json-file>` runs the shared check on the form's
//!   other fields, read from the file. `--kind rules` asks the running daemon, never one it
//!   starts, what the rules hook would ask before a tool runs, changes nothing, and says why when
//!   it cannot.
//! - `rdy hook install|remove --kind code --repo <name>` and `--kind edit --harness claude-code
//!   [--worktree <name>]` install or remove a hook through the project's local hook host.
//! - `rdy hook run-code --repo <name> --message-file <path>` is what Git's `commit-msg` launcher
//!   runs, and `rdy hook run-edit --harness claude-code` what Claude Code's `PostToolUse` entry
//!   runs with one event on stdin.
//! - `rdy hook install|remove --kind rules --harness claude-code [--worktree <name>]` installs or
//!   removes the rules hook (D-CDC9J), and `rdy hook run-rules --harness claude-code` is what its
//!   `SessionStart` and `PreToolUse` entries run with one event on stdin. On `SessionStart` it
//!   prints the pairing line for the model; after a compaction or a clear it first asks the
//!   running daemon, never a daemon it starts, to retire the paired session's kungfu values. On
//!   `PreToolUse` for an edit or a shell command it asks the running daemon which rulesets cover
//!   the call that the paired session does not hold, and adds their notes for the model
//!   (D-CDC9J); anything else, and every failure, prints nothing.
//!
//! The public commands keep the ordinary CLI contract: a usage error is the parser's exit 2 and
//! a refused form exits 1. The host entry points never fail the action they look at: every
//! operational failure is a `W_HOOK_UNAVAILABLE` warning, and they exit 0. Each host run is
//! bounded by [`hook_deadline`]: a worker process (this binary again) does the work under a run
//! context with a slightly earlier deadline, so it stops and reaps its own Git children, and the
//! entry point kills and reaps the worker through its own process handle if it is still running
//! at the deadline. A worker that dies closes its daemon connection, which cancels the daemon's
//! run. The worker reads the caller's staged diff in this process, with the index Git names;
//! the daemon never infers it.
use crate::conn::{Conn, Env, call, find_project};
use clap::{Args, Subcommand};
use rdy_daemon::hooks::{COVERAGE_OP, RulesQuery, SHELL_TOOL};
use rdy_daemon::{Attempt, ErrorReply, Hello, PROTO_VERSION, Proto, RunDir};
use rdy_engine::hooks::{
    HookCheck, HookKind, HookWarning, MAX_HOOK_INPUT, MAX_HOOK_MESSAGE, PRE_TOOL_USE,
    RULES_MATCHER, RunContext, RunPolicy, SESSION_START, Unavailable, collect_staged, form_error,
    hook_deadline, limit, pairing_line, retired_line,
};
use rdy_engine::kungfu_session::check_harness_session;
use rdy_engine::{E_IO, RdyError};
use serde_json::{Map, Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

#[derive(Subcommand)]
pub(crate) enum HookCmd {
    /// Run a hook check: rdy hook check --kind <code|edit|rules> --input <json-file>. The file holds the check's other fields: repo, checkout, head, paths and message for code; paths for edit; harness_session, tool, and paths (absolute) or command (Bash) for rules, which asks the running daemon which rulesets cover that tool call and the paired session does not hold. It warns and changes nothing. The chat path is rdy_hook, for code and edit.
    Check(CheckArgs),
    /// Install a hook: the Git commit-msg warning of a linked code repo (--kind code --repo <name>), Claude Code's PostToolUse warning for Edit and Write (--kind edit --harness claude-code [--worktree <name>]), or Claude Code's rules hook on SessionStart and PreToolUse in .claude/settings.json (--kind rules --harness claude-code [--worktree <name>]). A person's own file or entry is never replaced. The chat path is rdy_hook, for code and edit.
    Install(TargetArgs),
    /// Remove a hook that rdy installed: only its exact bytes or settings entry go. The chat path is rdy_hook.
    Remove(TargetArgs),
    /// The code hook's entry point, run by Git's commit-msg launcher: warns when the staged change touches code anchored to a decision and the message has no Implements trailer. It always exits 0.
    RunCode(RunCodeArgs),
    /// The edit hook's entry point, run by Claude Code after an Edit or Write with the event on standard input: warns when the edit changed rdy working-copy files. It always exits 0.
    RunEdit(RunEditArgs),
    /// The rules hook's entry point, run by Claude Code on SessionStart and PreToolUse with the event on standard input: on SessionStart it prints the line that pairs the harness session with rdy, and after a compaction or a clear it first asks the running daemon to retire the session's rules. Before an edit or a shell command it notes each ruleset that covers it and the paired session does not hold. It never blocks and always exits 0.
    RunRules(RunEditArgs),
}

#[derive(Args)]
pub(crate) struct CheckArgs {
    /// The check: code (a commit), edit (an agent's edit) or rules (a tool call's rulesets).
    #[arg(long, value_parser = ["code", "edit", "rules"])]
    kind: String,
    /// A JSON file with the check's other fields.
    #[arg(long)]
    input: PathBuf,
}

#[derive(Args)]
pub(crate) struct TargetArgs {
    /// The hook: code (Git commit-msg), edit (Claude Code PostToolUse) or rules (Claude Code SessionStart and PreToolUse).
    #[arg(long, value_parser = ["code", "edit", "rules"])]
    kind: String,
    /// The linked code repo, as code_repos names it (--kind code).
    #[arg(long)]
    repo: Option<String>,
    /// The harness of an edit or rules hook (--kind edit, --kind rules).
    #[arg(long, value_parser = ["claude-code"])]
    harness: Option<String>,
    /// A registered worktree to install the edit or rules hook in (default: the project root).
    #[arg(long)]
    worktree: Option<String>,
}

#[derive(Args)]
pub(crate) struct RunCodeArgs {
    /// The linked code repo, as code_repos names it.
    #[arg(long)]
    repo: String,
    /// The commit message file Git passes to its commit-msg hook.
    #[arg(long)]
    message_file: PathBuf,
}

#[derive(Args)]
pub(crate) struct RunEditArgs {
    /// The harness that sends the event.
    #[arg(long, value_parser = ["claude-code"])]
    harness: String,
}

// ---------------------------------------------------------------------------------------------
// The public commands
// ---------------------------------------------------------------------------------------------

/// `rdy hook check|install|remove`: one `hook` op, through the daemon or in this process.
pub(crate) fn run(env: &Env, cmd: HookCmd) -> Result<(Value, String), ErrorReply> {
    match cmd {
        HookCmd::Check(a) => {
            let req = check_request(&a)?;
            let v = if a.kind == HookKind::Rules.as_str() {
                rules_check(env, req)?
            } else {
                call(env, "hook", req)?
            };
            let text = check_text(&v);
            Ok((v, text))
        }
        HookCmd::Install(a) => target(env, "install", &a),
        HookCmd::Remove(a) => target(env, "remove", &a),
        HookCmd::RunCode(_) | HookCmd::RunEdit(_) | HookCmd::RunRules(_) => {
            unreachable!("handled in main")
        }
    }
}

/// Whether `cmd` is a host entry point, which main runs before any other step that can fail.
pub(crate) fn is_host(cmd: &HookCmd) -> bool {
    matches!(
        cmd,
        HookCmd::RunCode(_) | HookCmd::RunEdit(_) | HookCmd::RunRules(_)
    )
}

/// At most `max` bytes of the file at `path`; more is `E_LIMIT` in `unit`, refused before it is
/// read in full.
fn read_bounded(path: &Path, max: usize, unit: &str) -> Result<Vec<u8>, RdyError> {
    let io = |e: std::io::Error| {
        RdyError::new(
            E_IO,
            format!("{}: {e}", rdy_engine::display_path(path)),
            "check the file, then run the hook again",
        )
    };
    let file = std::fs::File::open(path).map_err(io)?;
    bounded(file, max, unit)
}

/// At most `max` bytes of `r`; more is `E_LIMIT` in `unit`, a read failure `E_IO`.
fn bounded(r: impl Read, max: usize, unit: &str) -> Result<Vec<u8>, RdyError> {
    let mut buf = Vec::new();
    r.take(max as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| RdyError::new(E_IO, e.to_string(), "run the hook again"))?;
    if buf.len() > max {
        return Err(limit(max, unit));
    }
    Ok(buf)
}

/// The `check` request: the input file's fields (a JSON object of at most [`MAX_HOOK_INPUT`]
/// bytes, naming neither `op` nor `kind`) with the command's `op` and `kind`.
fn check_request(a: &CheckArgs) -> Result<Value, ErrorReply> {
    let bytes = read_bounded(&a.input, MAX_HOOK_INPUT, "bytes")?;
    let v: Value = serde_json::from_slice(&bytes)
        .map_err(|e| form_error(format!("the input is not JSON ({e})")))?;
    let Value::Object(mut fields) = v else {
        return Err(form_error("the input is not a JSON object").into());
    };
    for key in ["op", "kind"] {
        if fields.contains_key(key) {
            return Err(form_error(format!(
                "remove {key} from the input: the command line gives it"
            ))
            .into());
        }
    }
    fields.insert("op".into(), json!("check"));
    fields.insert("kind".into(), json!(a.kind));
    Ok(Value::Object(fields))
}

/// `rdy hook check --kind rules`: the rules hook's query as a look, through the project's
/// running daemon, which alone holds the pairing. A refused form is refused here; a query that
/// could not run is its unavailable warning, with the cause.
fn rules_check(env: &Env, req: Value) -> Result<Value, ErrorReply> {
    RulesQuery::parse(&req)?;
    crate::conn::require_project(&env.project)?;
    let ctx = RunContext::for_run(RunPolicy::of_process(), Instant::now() + hook_deadline());
    Ok(match daemon_hook(env, req, &ctx) {
        Ok(Some(v)) => v,
        Ok(None) => unavailable(HookKind::Rules, Unavailable::Deadline, None),
        Err(e) => rdy_daemon::hooks::warn_only(HookKind::Rules, Err(engine_error(e))),
    })
}

/// The `install` or `remove` request of `a`: only the options given.
fn target_request(op: &str, a: &TargetArgs) -> Value {
    let mut m = Map::new();
    m.insert("op".into(), json!(op));
    m.insert("kind".into(), json!(a.kind));
    for (key, value) in [
        ("repo", &a.repo),
        ("harness", &a.harness),
        ("worktree", &a.worktree),
    ] {
        if let Some(v) = value {
            m.insert(key.into(), json!(v));
        }
    }
    Value::Object(m)
}

fn target(env: &Env, op: &str, a: &TargetArgs) -> Result<(Value, String), ErrorReply> {
    let v = call(env, "hook", target_request(op, a))?;
    let text = install_text(&v);
    Ok((v, text))
}

// ---------------------------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------------------------

/// The lines of one hook warning: its code and message, its fix, the paths it names, how many
/// more, and the underlying error.
pub(crate) fn warning_lines(w: &Value) -> Vec<String> {
    let s = |k: &str| w[k].as_str().unwrap_or_default();
    let mut out = vec![
        format!("{}: {}", s("code"), s("message")),
        format!("fix: {}", s("fix")),
    ];
    for p in w["paths"].as_array().into_iter().flatten() {
        out.push(format!("  {}", p.as_str().unwrap_or_default()));
    }
    if let Some(n) = w["omitted"].as_u64() {
        out.push(format!("  and {n} more"));
    }
    if let Some(d) = w.get("diagnostic") {
        out.push(format!(
            "  ({}: {})",
            d["code"].as_str().unwrap_or_default(),
            d["message"].as_str().unwrap_or_default()
        ));
    }
    out
}

/// Every warning of a result, as lines.
fn warnings_text(v: &Value) -> Vec<String> {
    v["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(warning_lines)
        .collect()
}

/// A check's text: its warnings, or what it found, or that it found nothing. An incomplete check
/// always carries its unavailable warning, so it never reads as clean. A rules check also says
/// when the harness session is not paired.
fn check_text(v: &Value) -> String {
    let mut lines = warnings_text(v);
    lines.extend(note_lines(v));
    if lines.is_empty() && v["paired"] == false {
        return "checked rules: the harness session is not paired".to_string();
    }
    if lines.is_empty() && v["checked"] == true {
        return format!(
            "checked {}: no warning",
            v["kind"].as_str().unwrap_or_default()
        );
    }
    lines.join("\n")
}

/// The coverage notes of a rules result.
fn note_lines(v: &Value) -> Vec<String> {
    v["notes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str().map(str::to_string))
        .collect()
}

/// An install's or remove's text: each file with its result, then the warnings.
pub(crate) fn install_text(v: &Value) -> String {
    let kind = v["kind"].as_str().unwrap_or_default();
    let mut lines: Vec<String> = v["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            format!(
                "{kind} hook {}: {}",
                f["result"].as_str().unwrap_or_default(),
                f["path"].as_str().unwrap_or_default()
            )
        })
        .collect();
    lines.extend(warnings_text(v));
    lines.join("\n")
}

// ---------------------------------------------------------------------------------------------
// The host entry points
// ---------------------------------------------------------------------------------------------

/// Set in the worker's environment: this process does the run and prints its result as JSON.
const WORKER_ENV: &str = "RDY_HOOK_WORKER";

/// How long before the host deadline the worker's own run stops, so it can reap its Git
/// children and answer before the entry point kills it.
const CLEANUP_MARGIN: Duration = Duration::from_millis(250);

/// The most bytes of a worker's answer the entry point reads.
const MAX_WORKER_REPLY: usize = MAX_HOOK_INPUT;

/// Set in the rules hook worker's environment: the harness session whose values it retires.
const HARNESS_SESSION_ENV: &str = "RDY_HOOK_HARNESS_SESSION";

fn kind_of(cmd: &HookCmd) -> HookKind {
    match cmd {
        HookCmd::RunCode(_) => HookKind::Code,
        HookCmd::RunRules(_) => HookKind::Rules,
        _ => HookKind::Edit,
    }
}

/// The unavailable check of `kind` for `reason`, as JSON.
fn unavailable(kind: HookKind, reason: Unavailable, cause: Option<&RdyError>) -> Value {
    to_json(&HookCheck {
        kind,
        checked: false,
        warnings: vec![HookWarning::unavailable(reason, cause)],
    })
}

fn to_json<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// A daemon or connection refusal as the engine error a host run's warning carries: the
/// engine's own spelling of its code when it has one.
fn engine_error(e: ErrorReply) -> RdyError {
    let daemon = [
        rdy_daemon::E_DAEMON_START,
        rdy_daemon::E_DAEMON_VERSION,
        rdy_daemon::E_DAEMON_GONE,
    ];
    match rdy_engine::core_error_code(&e.code).or_else(|| daemon.into_iter().find(|c| *c == e.code))
    {
        Some(code) => RdyError::new(code, e.message, e.fix),
        None => RdyError::new(E_IO, format!("{}: {}", e.code, e.message), e.fix),
    }
}

/// A host entry point (`rdy hook run-code`, `rdy hook run-edit`): the run under the host
/// deadline, then its output. It exits 0 whatever happened. The run's policy is read once, here,
/// and every context of the run is made under it.
pub(crate) fn host(cmd: &HookCmd, json: bool, project: Option<&Path>, no_daemon: bool) -> ExitCode {
    let kind = kind_of(cmd);
    let policy = RunPolicy::of_process();
    if std::env::var_os(WORKER_ENV).is_some() {
        let v = work(
            cmd,
            kind,
            project,
            no_daemon,
            &worker_context(policy, Instant::now()),
        );
        let _ = writeln!(std::io::stdout(), "{v}");
        return ExitCode::SUCCESS;
    }
    if kind == HookKind::Rules {
        rules_host(policy);
        return ExitCode::SUCCESS;
    }
    let ctx = host_context(policy, Instant::now());
    let v = supervise(kind, WorkerInput::Inherited, &ctx);
    emit(kind, &v, json);
    ExitCode::SUCCESS
}

/// The context of a host run that began at `start` under `policy`: [`hook_deadline`] after it.
fn host_context(policy: RunPolicy, start: Instant) -> RunContext {
    RunContext::for_run(policy, start + hook_deadline())
}

/// The worker's context, for a worker that began at `start`: under the deadline policy it stops
/// [`CLEANUP_MARGIN`] before the host's deadline, so it reaps its own children and answers first.
fn worker_context(policy: RunPolicy, start: Instant) -> RunContext {
    RunContext::for_run(
        policy,
        start + hook_deadline().saturating_sub(CLEANUP_MARGIN),
    )
}

/// The rules hook's entry point (D-CDC9J): one event on stdin. On `SessionStart` it prints Claude
/// Code's `hookSpecificOutput` with the lines of [`start_lines`] as additional context. On
/// `PreToolUse` it prints the same shape with the coverage notes of [`tool_notes`], and nothing
/// when there is none: a failure there adds no line to every edit. Any other event, and input
/// that names no event, prints nothing. It never sets a permission decision. The whole run, the
/// read of stdin included, is bounded by [`hook_deadline`]: input still open then prints
/// nothing. Under the completion policy the run waits for the input's end and each answer.
fn rules_host(policy: RunPolicy) {
    let ctx = host_context(policy, Instant::now());
    let (tx, rx) = channel();
    // left behind when stdin stays open: the process ends without it
    std::thread::spawn(move || {
        let _ = tx.send(bounded(std::io::stdin().lock(), MAX_HOOK_INPUT, "bytes"));
    });
    let read = match ctx.deadline() {
        Some(at) => rx
            .recv_timeout(at.saturating_duration_since(Instant::now()))
            .ok(),
        None => rx.recv().ok(),
    };
    let Some(Ok(bytes)) = read else {
        return;
    };
    let Ok(event) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let (name, lines) = match event["hook_event_name"].as_str() {
        Some(SESSION_START) => (
            SESSION_START,
            start_lines(&event, |id| {
                supervise(HookKind::Rules, WorkerInput::Retire(id), &ctx)
            }),
        ),
        Some(PRE_TOOL_USE) => (
            PRE_TOOL_USE,
            tool_notes(&event, |query| {
                supervise(HookKind::Rules, WorkerInput::Query(query), &ctx)
            }),
        ),
        _ => return,
    };
    if lines.is_empty() {
        return;
    }
    let out = json!({"hookSpecificOutput": {
        "hookEventName": name,
        "additionalContext": lines.join("\n"),
    }});
    println!("{out}");
}

/// The coverage notes of a `PreToolUse` event, as `ask` (the daemon's request) answers its
/// [`tool_query`]. An event that asks nothing, and a request that failed, give none.
fn tool_notes(event: &Value, ask: impl FnOnce(Value) -> Value) -> Vec<String> {
    tool_query(event)
        .map(|query| note_lines(&ask(query)))
        .unwrap_or_default()
}

/// The coverage request of a `PreToolUse` event: its harness session, its tool and the one file
/// its edit names or the shell command it runs. The content of an edit, the transcript and every
/// other field are never sent. `None` for another tool, or an event without these.
fn tool_query(event: &Value) -> Option<Value> {
    let id = event["session_id"]
        .as_str()
        .filter(|id| check_harness_session(id).is_ok())?;
    let tool = event["tool_name"]
        .as_str()
        .filter(|t| RULES_MATCHER.split('|').any(|m| m == *t))?;
    let (field, key) = match tool {
        SHELL_TOOL => ("command", "command"),
        "NotebookEdit" => ("notebook_path", "paths"),
        _ => ("file_path", "paths"),
    };
    let named = event["tool_input"][field].as_str()?;
    let mut query = json!({"op": COVERAGE_OP, "kind": HookKind::Rules.as_str(),
        "harness_session": id, "tool": tool});
    query[key] = if key == "paths" {
        json!([named])
    } else {
        json!(named)
    };
    Some(query)
}

/// The lines of a `SessionStart` event, one line each: after a compaction or a clear, the line
/// that says rdy retired the session's values when `retire` (the daemon's request) answers that
/// it found a paired session (`retired`), or in its place the `W_HOOK_UNAVAILABLE` line of its
/// failure; then the pairing line. An unpaired session gets the pairing line alone. An event with
/// no usable session id gives its `W_HOOK_UNAVAILABLE` line alone.
fn start_lines(event: &Value, retire: impl FnOnce(&str) -> Value) -> Vec<String> {
    let id = match event["session_id"].as_str() {
        Some(id) if check_harness_session(id).is_ok() => id,
        _ => {
            let e = form_error("the event names no harness session id");
            let w = HookWarning::unavailable(Unavailable::InvalidEvent, Some(&e));
            return vec![format!("{}: {}", w.code, w.message)];
        }
    };
    let mut lines = vec![];
    if let Some(retired) = event["source"].as_str().and_then(retired_line) {
        let v = retire(id);
        match v["warnings"].as_array().and_then(|w| w.first()) {
            Some(w) => lines.push(warning_lines(w).swap_remove(0)),
            None if v["retired"] == true => lines.push(retired),
            None => {}
        }
    }
    lines.push(pairing_line(id));
    lines
}

/// What a worker is given to do besides its arguments.
enum WorkerInput<'a> {
    /// The edit hook's event is on stdin, which the worker reads; the code hook reads none.
    Inherited,
    /// The rules hook: the harness session whose values retire.
    Retire(&'a str),
    /// The rules hook: the coverage request, sent on the worker's stdin (a command may be too
    /// long for the environment).
    Query(Value),
}

/// Runs this binary again as the worker of this host run, with the same arguments, and waits
/// for its answer as `ctx` selects ([`wait_for`]): until its deadline, [`hook_deadline`] after
/// the run began, or under the completion policy until the worker's output ends. A worker still
/// running at the deadline, or when `ctx` is cancelled, is killed and reaped through its own
/// handle, and the answer is the `deadline` warning.
fn supervise(kind: HookKind, input: WorkerInput<'_>, ctx: &RunContext) -> Value {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            let e = RdyError::new(E_IO, e.to_string(), "run the hook again");
            return unavailable(kind, Unavailable::Io, Some(&e));
        }
    };
    let mut cmd = Command::new(exe);
    cmd.args(std::env::args_os().skip(1))
        .env(WORKER_ENV, "1")
        // the edit hook's event is on stdin: the worker reads it, under the deadline
        .stdin(match (kind, &input) {
            (HookKind::Edit, _) => Stdio::inherit(),
            (_, WorkerInput::Query(_)) => Stdio::piped(),
            _ => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_remove(HARNESS_SESSION_ENV);
    if let WorkerInput::Retire(id) = input {
        cmd.env(HARNESS_SESSION_ENV, id);
    }
    rdy_engine::no_console_window(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let e = RdyError::new(
                E_IO,
                format!("starting the hook worker: {e}"),
                "run the hook again",
            );
            return unavailable(kind, Unavailable::Io, Some(&e));
        }
    };
    if let WorkerInput::Query(query) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        // written aside: a worker that does not read it is still killed at the deadline
        std::thread::spawn(move || {
            let _ = stdin.write_all(query.to_string().as_bytes());
        });
    }
    let Some(out) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        let e = RdyError::new(
            E_IO,
            "the hook worker has no output pipe",
            "run the hook again",
        );
        return unavailable(kind, Unavailable::Io, Some(&e));
    };
    let (tx, rx) = channel();
    let cancelled = std::sync::Mutex::new(tx.clone());
    ctx.on_cancel(move || {
        let _ = cancelled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(Heard::Cancelled);
    });
    // left behind on a kill: the dead worker closes the pipe and ends the read
    std::thread::spawn(move || {
        let _ = tx.send(Heard::Reply(bounded(out, MAX_WORKER_REPLY, "bytes")));
    });
    await_worker(kind, ctx, &rx, &mut child, &mut RealWait)
}

/// What the supervisor hears while it waits on its worker.
enum Heard {
    /// The worker's output, read to its end (or past its bound, or failed).
    Reply(Result<Vec<u8>, RdyError>),
    /// The run's context was cancelled.
    Cancelled,
}

/// How the supervisor waits on its worker: until an instant, or for the worker's own end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitFor {
    /// The worker's output end, or the run's cancellation: the completion policy.
    Completion,
    /// That, or the deadline at this instant, whichever comes first.
    Until(Instant),
}

/// The supervisor's wait under `ctx`: its deadline, [`hook_deadline`] from now where a context of
/// the deadline policy has none, and the worker's own end under the completion policy.
fn wait_for(ctx: &RunContext) -> WaitFor {
    ctx.wait_until(|| Instant::now() + hook_deadline())
        .map_or(WaitFor::Completion, WaitFor::Until)
}

/// The supervisor's wait itself: `None` when the wait passed its instant first.
trait Await {
    fn next(&mut self, rx: &Receiver<Heard>, wait: WaitFor) -> Option<Heard>;
}

/// The wait a host run makes.
struct RealWait;

impl Await for RealWait {
    fn next(&mut self, rx: &Receiver<Heard>, wait: WaitFor) -> Option<Heard> {
        match wait {
            // every sender gone is no answer
            WaitFor::Completion => Some(rx.recv().unwrap_or(Heard::Reply(Err(no_result())))),
            WaitFor::Until(at) => {
                match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(heard) => Some(heard),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => Some(Heard::Reply(Err(no_result()))),
                }
            }
        }
    }
}

/// A worker process, as the supervisor ends it.
trait Worker {
    /// Ends the worker; one already ended is no error.
    fn kill(&mut self);
    /// Waits for the worker's exit.
    fn reap(&mut self);
}

impl Worker for std::process::Child {
    fn kill(&mut self) {
        let _ = std::process::Child::kill(self);
    }

    fn reap(&mut self) {
        let _ = self.wait();
    }
}

/// The refusal of a worker that answered nothing a check can be.
fn no_result() -> RdyError {
    RdyError::new(E_IO, "the hook worker gave no result", "run the hook again")
}

/// The supervisor's wait on its started `worker`, whose output and the run's cancellation reach
/// `rx`: the worker's result once its output ended and it is reaped; the `deadline` warning, the
/// worker killed and reaped, when the wait `ctx` selects ends first or `ctx` is cancelled.
fn await_worker(
    kind: HookKind,
    ctx: &RunContext,
    rx: &Receiver<Heard>,
    worker: &mut dyn Worker,
    wait: &mut dyn Await,
) -> Value {
    match wait.next(rx, wait_for(ctx)) {
        Some(Heard::Reply(read)) => {
            worker.reap();
            match read {
                Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .filter(|v| v["kind"].is_string() && v["warnings"].is_array())
                    .unwrap_or_else(|| unavailable(kind, Unavailable::Io, Some(&no_result()))),
                Err(e) => unavailable(kind, Unavailable::Io, Some(&e)),
            }
        }
        Some(Heard::Cancelled) | None => {
            worker.kill();
            worker.reap();
            unavailable(kind, Unavailable::Deadline, None)
        }
    }
}

/// Prints a host run's result. The code hook: the result as JSON with `--json`, else its
/// warnings on stderr (Git shows them; a clean check prints nothing). The edit hook: Claude
/// Code's `hookSpecificOutput` with the warnings as additional context, and nothing for a clean
/// check; no decision, no blocking field and no change to the tool's output.
fn emit(kind: HookKind, v: &Value, json: bool) {
    let lines = warnings_text(v);
    match kind {
        HookKind::Code if json => println!("{v}"),
        HookKind::Code => {
            for line in lines {
                eprintln!("{line}");
            }
        }
        HookKind::Edit => {
            if !lines.is_empty() {
                let out = json!({"hookSpecificOutput": {
                    "hookEventName": rdy_daemon::hooks::EDIT_EVENT,
                    "additionalContext": lines.join("\n"),
                }});
                println!("{out}");
            }
        }
        // the rules hook prints its own output (`rules_host`)
        HookKind::Rules => {}
    }
}

/// The worker's run: the check's result as JSON, or the unavailable warning that says why.
fn work(
    cmd: &HookCmd,
    kind: HookKind,
    project: Option<&Path>,
    no_daemon: bool,
    ctx: &RunContext,
) -> Value {
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            let e = RdyError::new(E_IO, e.to_string(), "run from an existing directory");
            return unavailable(kind, Unavailable::Project, Some(&e));
        }
    };
    let env = Env {
        project: project
            .map(Path::to_path_buf)
            .unwrap_or_else(|| find_project(&cwd)),
        cwd,
        no_daemon: no_daemon || std::env::var("RDY_NO_DAEMON").is_ok_and(|v| v == "1"),
        place: None,
    };
    let req = match cmd {
        HookCmd::RunCode(a) => code_request(&env, a, ctx),
        HookCmd::RunEdit(_) => edit_request(),
        HookCmd::RunRules(_) if std::env::var_os(HARNESS_SESSION_ENV).is_some() => {
            return retire(&env, ctx);
        }
        HookCmd::RunRules(_) => return cover(&env, ctx),
        _ => unreachable!("only host entry points run as workers"),
    };
    match req {
        Ok(req) => hook_call(&env, kind, req, ctx),
        Err(Stopped::Check(check)) => to_json(&check),
        Err(Stopped::Refused(e)) => rdy_daemon::hooks::warn_only(kind, Err(e)),
    }
}

/// Why a host run has no request to send.
enum Stopped {
    /// The collector's own unavailable result.
    Check(HookCheck),
    /// A refusal, which becomes its unavailable warning.
    Refused(RdyError),
}

/// The code check of the commit Git is making: the message, then the caller's checkout, HEAD
/// and staged paths, collected here with the index Git names.
fn code_request(env: &Env, a: &RunCodeArgs, ctx: &RunContext) -> Result<Value, Stopped> {
    let message = read_bounded(&a.message_file, MAX_HOOK_MESSAGE, "message bytes")
        .map_err(Stopped::Refused)?;
    let index = std::env::var_os("GIT_INDEX_FILE");
    let staged = collect_staged(&env.cwd, index.as_deref(), ctx).map_err(Stopped::Check)?;
    Ok(json!({
        "op": "check",
        "kind": "code",
        "repo": a.repo,
        "checkout": staged.checkout,
        "head": staged.head,
        "paths": staged.paths,
        "message": String::from_utf8_lossy(&message),
    }))
}

/// The edit check of one Claude Code event on stdin: a `PostToolUse` event of `Edit` or `Write`,
/// whose file path alone is sent. Its other fields (the transcript, the content, the tool's
/// output) are never read further or sent.
fn edit_request() -> Result<Value, Stopped> {
    let bytes =
        bounded(std::io::stdin().lock(), MAX_HOOK_INPUT, "bytes").map_err(Stopped::Refused)?;
    let invalid = |why: &str| Stopped::Refused(form_error(format!("the event {why}")));
    let event: Value = serde_json::from_slice(&bytes).map_err(|_| invalid("is not JSON"))?;
    if event["hook_event_name"] != rdy_daemon::hooks::EDIT_EVENT {
        return Err(invalid("is no PostToolUse event"));
    }
    if !matches!(event["tool_name"].as_str(), Some("Edit" | "Write")) {
        return Err(invalid("is no Edit or Write result"));
    }
    let Some(path) = event["tool_input"]["file_path"].as_str() else {
        return Err(invalid("names no file path"));
    };
    Ok(json!({"op": "check", "kind": "edit", "paths": [path]}))
}

/// One `hook` op under `ctx`: through the daemon, or in this process with the local hook host.
/// Every refusal is its unavailable warning, and a passed deadline the `deadline` one.
fn hook_call(env: &Env, kind: HookKind, req: Value, ctx: &RunContext) -> Value {
    if ctx.stopped().is_some() {
        return unavailable(kind, Unavailable::Deadline, None);
    }
    let mut conn = match Conn::open(env) {
        Ok(c) => c,
        Err(e) => return rdy_daemon::hooks::warn_only(kind, Err(engine_error(e))),
    };
    let out = conn.op_within("hook", req, ctx);
    // a connection the deadline left waiting closes here, which cancels the daemon's run
    conn.close();
    match out {
        Ok(Some(v)) => v,
        Ok(None) => unavailable(kind, Unavailable::Deadline, None),
        Err(e) => rdy_daemon::hooks::warn_only(kind, Err(engine_error(e))),
    }
}

/// The rules hook worker's retire run (D-CDC9J "Compaction (stage 2)"): the `retire` request for
/// the harness session its entry point named, sent to the project's running daemon under `ctx`. A
/// clean result with the daemon's `retired` flag (whether it found a paired session) when the
/// daemon answered; else the unavailable warning that says why.
fn retire(env: &Env, ctx: &RunContext) -> Value {
    let kind = HookKind::Rules;
    let id = match std::env::var(HARNESS_SESSION_ENV) {
        Ok(id) if check_harness_session(&id).is_ok() => id,
        _ => return unavailable(kind, Unavailable::InvalidEvent, None),
    };
    let request = json!({"op": rdy_daemon::hooks::RETIRE_OP, "kind": kind.as_str(),
        "harness_session": id});
    match rules_call(env, request, ctx) {
        Ok(reply) => {
            let mut v = to_json(&HookCheck {
                kind,
                checked: true,
                warnings: vec![],
            });
            v["retired"] = reply["retired"].clone();
            v
        }
        Err(warning) => warning,
    }
}

/// The rules hook worker's coverage run (D-CDC9J "Coverage (stage 3)"): the request its entry
/// point wrote on stdin, answered by the project's running daemon under `ctx`, or the
/// unavailable warning that says why, which the entry point does not print.
fn cover(env: &Env, ctx: &RunContext) -> Value {
    // JSON escapes may make the request longer than the event it came from
    let request = bounded(std::io::stdin().lock(), 8 * MAX_HOOK_INPUT, "bytes").and_then(|b| {
        serde_json::from_slice::<Value>(&b).map_err(|_| form_error("the request is not JSON"))
    });
    match request {
        Ok(request) => rules_call(env, request, ctx).unwrap_or_else(|warning| warning),
        Err(e) => rdy_daemon::hooks::warn_only(HookKind::Rules, Err(e)),
    }
}

/// The running daemon's answer to the rules `request` under `ctx`, or the unavailable warning
/// that says why there is none.
fn rules_call(env: &Env, request: Value, ctx: &RunContext) -> Result<Value, Value> {
    let kind = HookKind::Rules;
    if ctx.stopped().is_some() {
        return Err(unavailable(kind, Unavailable::Deadline, None));
    }
    match daemon_hook(env, request, ctx) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err(unavailable(kind, Unavailable::Deadline, None)),
        Err(e) => Err(rdy_daemon::hooks::warn_only(kind, Err(engine_error(e)))),
    }
}

/// `E_DAEMON_GONE`: no daemon serves the project. The rules hook never starts one: only a
/// running daemon holds the pairing.
fn no_daemon() -> ErrorReply {
    RdyError::new(
        rdy_daemon::E_DAEMON_GONE,
        "no rdy daemon is running for this project",
        "run any rdy command in the project to start its daemon",
    )
    .into()
}

/// One `hook` op through the project's running daemon, awaited until `ctx`'s deadline:
/// `Ok(None)` when the deadline passed first. Under the completion policy it awaits the actual
/// reply ([`RunContext::wait_until`]). A project with no daemon running, or a session run with
/// `--no-daemon`, is [`no_daemon`]; no daemon is started.
fn daemon_hook(env: &Env, request: Value, ctx: &RunContext) -> Result<Option<Value>, ErrorReply> {
    if env.no_daemon {
        return Err(no_daemon());
    }
    crate::conn::require_project(&env.project)?;
    let (actor, run) = crate::conn::session_env()?;
    let run_dir = RunDir::of_project(&env.project);
    let project = run_dir.project_id().map_err(|_| no_daemon())?;
    let hello = Hello {
        mcp_tools: None,
        rdy: PROTO_VERSION,
        version: crate::conn::VERSION.to_string(),
        build: rdy_daemon::BUILD.to_string(),
        proto: Proto::Ctl,
        cwd: env.cwd.clone(),
        project,
    };
    let until = call_until(ctx, Instant::now());
    // a daemon another process starts is waited for as any start is, when the run has no deadline
    let started_by = until
        .unwrap_or_else(|| Instant::now() + rdy_engine::serve_config(&env.project).start_timeout);
    let rt = crate::conn::runtime()?;
    let call = async {
        let mut client = match rdy_daemon::connect(&run_dir, &hello).await {
            Attempt::Ready(c) => c,
            Attempt::Starting(p) => p.wait(started_by, &mut |_| {}).await?,
            Attempt::Refused(e) => return Err(e),
            Attempt::Exiting | Attempt::NoDaemon(_) => return Err(no_daemon()),
        };
        client
            .ctl("session", json!({"actor": actor, "run": run}))
            .await?;
        let out = client.ctl("hook", request).await;
        client.close();
        out
    };
    rt.block_on(async {
        let Some(until) = until else {
            return call.await.map(Some);
        };
        match tokio::time::timeout_at(tokio::time::Instant::from_std(until), call).await {
            Ok(out) => out.map(Some),
            Err(_) => Ok(None),
        }
    })
}

/// When a daemon call under `ctx` made at `now` gives up: the context's deadline, else
/// [`hook_deadline`] from `now` under the deadline policy, and never under the completion policy.
fn call_until(ctx: &RunContext, now: Instant) -> Option<Instant> {
    ctx.wait_until(|| now + hook_deadline())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// m4a3: a warning's lines name its code, message, fix, paths, the omitted count and the
    /// underlying error; a clean check says so, and an incomplete one never reads as clean.
    #[test]
    fn m4a3_hook_text_never_shows_an_incomplete_check_as_clean() {
        let w = json!({"code": "W_HOOK_NO_CITATION", "message": "m.", "fix": "f.",
            "paths": ["a.rs"], "omitted": 2,
            "diagnostic": {"code": "E_IO", "message": "x"}});
        assert_eq!(
            warning_lines(&w),
            [
                "W_HOOK_NO_CITATION: m.",
                "fix: f.",
                "  a.rs",
                "  and 2 more",
                "  (E_IO: x)"
            ]
        );
        assert_eq!(
            check_text(&json!({"kind": "code", "checked": true, "warnings": []})),
            "checked code: no warning"
        );
        let incomplete = json!({"kind": "edit", "checked": false, "warnings": [
            {"code": "W_HOOK_UNAVAILABLE", "message": "The rdy hook could not check this action: deadline.", "fix": "f."}]});
        assert!(check_text(&incomplete).starts_with("W_HOOK_UNAVAILABLE"));
        assert_eq!(
            install_text(
                &json!({"kind": "code", "files": [{"path": "/x/commit-msg", "result": "kept"}], "warnings": []})
            ),
            "code hook kept: /x/commit-msg"
        );
    }

    /// m4a3: install and remove send only the options given; the shared form refuses the rest.
    #[test]
    fn m4a3_target_requests_send_only_given_options() {
        let a = TargetArgs {
            kind: "edit".into(),
            repo: None,
            harness: Some("claude-code".into()),
            worktree: Some("wt".into()),
        };
        assert_eq!(
            target_request("install", &a),
            json!({"op": "install", "kind": "edit", "harness": "claude-code", "worktree": "wt"})
        );
        let a = TargetArgs {
            kind: "code".into(),
            repo: Some("app".into()),
            harness: None,
            worktree: None,
        };
        assert_eq!(
            target_request("remove", &a),
            json!({"op": "remove", "kind": "code", "repo": "app"})
        );
    }

    /// r65010: a start's lines, one line each: the retired line or its unavailable line in its
    /// place before the pairing line, and the daemon asked only after a compaction or a clear.
    #[test]
    fn r65010_start_lines_follow_the_settled_order() {
        let start = |source: &str| json!({"hook_event_name": "SessionStart", "session_id": "h1", "source": source});
        let never = |_: &str| -> Value { panic!("no daemon request on this start") };
        assert_eq!(start_lines(&start("startup"), never), [pairing_line("h1")]);
        assert_eq!(start_lines(&start("resume"), never), [pairing_line("h1")]);
        let clean = |id: &str| {
            assert_eq!(id, "h1");
            json!({"kind": "rules", "checked": true, "warnings": [], "retired": true})
        };
        // a session no pairing was found for retired nothing: only the pairing line
        for reply in [
            json!({"kind": "rules", "checked": true, "warnings": [], "retired": false}),
            json!({"kind": "rules", "checked": true, "warnings": []}),
        ] {
            assert_eq!(
                start_lines(&start("compact"), |_| reply.clone()),
                [pairing_line("h1")],
                "{reply}"
            );
        }
        assert_eq!(
            start_lines(&start("compact"), clean),
            [retired_line("compact").unwrap(), pairing_line("h1")]
        );
        assert_eq!(
            start_lines(&start("clear"), clean),
            [retired_line("clear").unwrap(), pairing_line("h1")]
        );
        let down = |_: &str| unavailable(HookKind::Rules, Unavailable::Deadline, None);
        assert_eq!(
            start_lines(&start("compact"), down),
            [
                "W_HOOK_UNAVAILABLE: The rdy hook could not check this action: deadline."
                    .to_string(),
                pairing_line("h1")
            ]
        );
        for bad in [
            json!({"hook_event_name": "SessionStart"}),
            json!({"session_id": "", "source": "compact"}),
            json!({"session_id": 7}),
        ] {
            let lines = start_lines(&bad, never);
            assert_eq!(lines.len(), 1, "{bad}");
            assert!(lines[0].ends_with("invalid event."), "{bad}: {lines:?}");
        }
    }

    /// r65013: a `PreToolUse` event asks only its tool and the file or command it names, and
    /// prints only the daemon's notes: a failed request adds nothing.
    #[test]
    fn r65013_a_tool_event_sends_only_what_it_names() {
        let event = |tool: &str, input: Value| {
            json!({"session_id": "h1", "hook_event_name": "PreToolUse", "tool_name": tool,
                "transcript_path": "/x", "tool_input": input})
        };
        assert_eq!(
            tool_query(&event(
                "Write",
                json!({"file_path": "/p/a", "content": "secret"})
            )),
            Some(
                json!({"op": "coverage", "kind": "rules", "harness_session": "h1",
                "tool": "Write", "paths": ["/p/a"]})
            )
        );
        assert_eq!(
            tool_query(&event("NotebookEdit", json!({"notebook_path": "/p/n"}))).unwrap()["paths"],
            json!(["/p/n"])
        );
        assert_eq!(
            tool_query(&event("Bash", json!({"command": "ls", "description": "d"}))),
            Some(
                json!({"op": "coverage", "kind": "rules", "harness_session": "h1",
                "tool": "Bash", "command": "ls"})
            )
        );
        for quiet in [
            event("Read", json!({"file_path": "/p/a"})),
            event("Edit", json!({})),
            event("Bash", json!({"file_path": "/p/a"})),
            json!({"tool_name": "Edit", "tool_input": {"file_path": "/p/a"}}),
        ] {
            assert_eq!(tool_query(&quiet), None, "{quiet}");
        }
        let edit = event("Edit", json!({"file_path": "/p/a"}));
        let down = |_: Value| unavailable(HookKind::Rules, Unavailable::Deadline, None);
        assert!(tool_notes(&edit, down).is_empty());
        let noted = |_: Value| json!({"notes": ["one", "two"]});
        assert_eq!(tool_notes(&edit, noted), ["one", "two"]);
    }

    /// A worker held after its start, as the supervisor sees it: what was done to it.
    #[derive(Default)]
    struct HeldWorker(Vec<&'static str>);

    impl Worker for HeldWorker {
        fn kill(&mut self) {
            self.0.push("kill");
        }

        fn reap(&mut self) {
            self.0.push("reap");
        }
    }

    /// The real wait, which first tells the test which wait the supervisor selected.
    struct Recorded(std::sync::mpsc::Sender<WaitFor>);

    impl Await for Recorded {
        fn next(&mut self, rx: &Receiver<Heard>, wait: WaitFor) -> Option<Heard> {
            let _ = self.0.send(wait);
            RealWait.next(rx, wait)
        }
    }

    /// A supervision's result, with what was done to the worker.
    type Supervision = std::thread::JoinHandle<(Value, Vec<&'static str>)>;

    /// One supervision of a held worker under `ctx`, on a thread of its own: the sender of the
    /// worker's output, the wait selected, and the supervision.
    fn supervised(ctx: &RunContext) -> (std::sync::mpsc::Sender<Heard>, WaitFor, Supervision) {
        let (tx, rx) = channel();
        let cancelled = std::sync::Mutex::new(tx.clone());
        ctx.on_cancel(move || {
            let _ = cancelled.lock().unwrap().send(Heard::Cancelled);
        });
        let (selected_tx, selected) = channel();
        let run = ctx.clone();
        let t = std::thread::spawn(move || {
            let mut worker = HeldWorker::default();
            let v = await_worker(
                HookKind::Code,
                &run,
                &rx,
                &mut worker,
                &mut Recorded(selected_tx),
            );
            (v, worker.0)
        });
        (tx, selected.recv().unwrap(), t)
    }

    /// The host's supervisor under the completion policy waits for the worker's own answer, past
    /// a deadline already passed: the wait it selects is the completion, and the worker's answer
    /// is the result once it is reaped. A cancellation still kills and reaps the worker. Under the
    /// deadline policy the same supervisor selects the deadline, and every context keeps its
    /// existing values. Channels hold the worker; nothing waits for time to pass.
    #[test]
    fn r700h_completion_waits_for_worker_result() {
        let passed = Instant::now();
        let payload = json!({"kind": "code", "checked": true, "warnings": [
            {"code": "W_HOOK_NO_CITATION", "message": "m.", "fix": "f.", "paths": ["src/a.rs"]}]});

        // completion: the worker's answer, whatever the deadline offered
        let ctx = host_context(RunPolicy::Completion, passed - hook_deadline());
        let (worker, selected, t) = supervised(&ctx);
        assert_eq!(
            selected,
            WaitFor::Completion,
            "the supervisor chose a deadline"
        );
        worker
            .send(Heard::Reply(Ok(payload.to_string().into_bytes())))
            .unwrap();
        let (v, done) = t.join().unwrap();
        assert_eq!(v, payload);
        assert_eq!(done, ["reap"], "the worker is reaped, never killed");

        // completion, cancelled: the worker is killed and reaped
        let ctx = host_context(RunPolicy::Completion, passed);
        let (_worker, selected, t) = supervised(&ctx);
        assert_eq!(selected, WaitFor::Completion);
        ctx.cancel();
        let (v, done) = t.join().unwrap();
        assert_eq!(v, unavailable(HookKind::Code, Unavailable::Deadline, None));
        assert_eq!(done, ["kill", "reap"]);

        // the deadline policy: the deadline is selected, and its expiry kills and reaps
        let ctx = host_context(RunPolicy::Deadline, passed - hook_deadline());
        let (_worker, selected, t) = supervised(&ctx);
        assert_eq!(selected, WaitFor::Until(passed));
        let (v, done) = t.join().unwrap();
        assert_eq!(v, unavailable(HookKind::Code, Unavailable::Deadline, None));
        assert_eq!(done, ["kill", "reap"]);

        // every context of a run, under each policy
        for (policy, host, worker, call) in [
            (RunPolicy::Completion, None, None, None),
            (
                RunPolicy::Deadline,
                Some(passed + hook_deadline()),
                Some(passed + hook_deadline().saturating_sub(CLEANUP_MARGIN)),
                Some(passed + hook_deadline()),
            ),
        ] {
            assert_eq!(host_context(policy, passed).deadline(), host, "{policy:?}");
            assert_eq!(
                worker_context(policy, passed).deadline(),
                worker,
                "{policy:?}"
            );
            assert_eq!(worker_context(policy, passed).policy(), policy);
            let no_deadline = if policy == RunPolicy::Completion {
                RunContext::for_run(policy, passed)
            } else {
                RunContext::new()
            };
            assert_eq!(call_until(&no_deadline, passed), call, "{policy:?}");
        }
        // the worker still stops its margin before the host's deadline
        assert_eq!(
            worker_context(RunPolicy::Deadline, passed).deadline(),
            Some(passed + hook_deadline().saturating_sub(CLEANUP_MARGIN))
        );
        let ctx = host_context(RunPolicy::Deadline, passed);
        assert_eq!(call_until(&ctx, passed), Some(passed + hook_deadline()));
        assert_eq!(wait_for(&ctx), WaitFor::Until(passed + hook_deadline()));
    }

    /// m4a3: a bounded read refuses one byte past its bound before keeping it all.
    #[test]
    fn m4a3_bounded_reads_refuse_past_the_bound() {
        assert_eq!(bounded(&b"abc"[..], 3, "bytes").unwrap(), b"abc");
        let e = bounded(&b"abcd"[..], 3, "bytes").unwrap_err();
        assert_eq!(e.code, rdy_engine::E_LIMIT);
        assert_eq!(e.message, "The hook input exceeds 3 bytes.");
    }
}
