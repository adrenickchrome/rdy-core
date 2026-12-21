//! An MCP stdio client for tests. The server is untrusted: every request has a deadline, and a
//! missing or late reply is a Critical failure (the server is killed and the test panics).
//!
//! A bounded session ([`McpClient::try_launch_bounded`] and the `try_` calls) is the fallible
//! form for a release check: it never panics, caps everything the server writes and returns a
//! [`McpFailure`].
use crate::daemon::Served;
use crate::platform;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a request waits for its reply before the server counts as hung: a deadline, not a
/// speed claim (the perf tier measures speed), so it is generous for a loaded machine.
pub const DEADLINE: Duration = Duration::from_secs(60);
/// The `protocolVersion` the client sends in its `initialize`.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// An eliciting session's whole exchange holds at most this many messages, both ways.
pub const EXCHANGE_MAX_MESSAGES: usize = 256;
/// An eliciting session's whole exchange holds at most this many bytes, both ways (each message
/// line with its LF). The server's stdout and stderr together have the same cap.
pub const EXCHANGE_MAX_BYTES: usize = 1 << 20;
/// An eliciting session sends at most this many tool calls, retries included.
pub const EXCHANGE_MAX_CALLS: usize = 32;
/// How long the simulated person may take to answer one form: the server's own continuation
/// bound. An answer at or past it is never sent.
pub const CONTINUATION_BOUND: Duration = rdy_mcp::elicitation::EXPIRY;

/// The protocol revision an eliciting session states, and how it states it: the QA
/// initialization option of a bounded session.
#[derive(Clone, Debug, PartialEq)]
pub enum Revision {
    /// `initialize` with `version` and `capabilities` (2025-11-25 and 2025-06-18): the server
    /// sends `elicitation/create` inside the call and waits for the answer.
    Initialize {
        version: String,
        capabilities: Value,
    },
    /// No `initialize`: each request states `version`, `capabilities` and the client's info in
    /// its `_meta` (2026-07-28). The server returns `input_required`, and the client retries
    /// the call with the bound continuation.
    Inline {
        version: String,
        capabilities: Value,
    },
}

/// One message of an eliciting session's exchange, in the order it was sent or taken.
#[derive(Clone, Debug, PartialEq)]
pub enum Exchanged {
    /// A request the client sent: `initialize` or a tool call.
    Request(Value),
    /// A notification the client sent.
    ClientNotification(Value),
    /// The client's answer to a server request.
    Response(Value),
    /// A request from the server: a form.
    ServerRequest(Value),
    /// The server's response to a request of the client.
    Reply(Value),
    /// A notification from the server.
    Notification(Value),
}

/// What the simulated person does with one form.
#[derive(Clone, Debug, PartialEq)]
pub enum PersonAct {
    /// The form's result (`{"action": ..., "content": ...}`): sent as the server request's
    /// `result`, or as the `inputRequests` entry's response.
    Answer(Value),
    /// A JSON-RPC error object in place of the result of an in-call form. An `inputRequests`
    /// entry has no error form, so there it is sent as the entry itself.
    Error(Value),
    /// The person leaves: the session is stopped and the call has no reply.
    Leave,
}

/// The injected clock of an eliciting session.
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// An eliciting session's revision, its exchange so far and its clock.
struct Eliciting {
    revision: Revision,
    exchange: Vec<Exchanged>,
    bytes: usize,
    clock: Clock,
    /// True while an elicited call waits: a form request is taken only then.
    asking: bool,
}

impl Eliciting {
    /// Records `e` (one line of `len` bytes), sent or taken; false once either cap is passed.
    fn record(&mut self, e: Exchanged, len: usize) -> bool {
        let bytes = self.bytes.saturating_add(len + 1);
        if self.exchange.len() >= EXCHANGE_MAX_MESSAGES || bytes > EXCHANGE_MAX_BYTES {
            return false;
        }
        self.bytes = bytes;
        self.exchange.push(e);
        true
    }
}

/// A message the client sends, by its shape.
fn sent(v: &Value) -> Exchanged {
    match (v.get("id").is_some(), v.get("method").is_some()) {
        (true, true) => Exchanged::Request(v.clone()),
        (false, _) => Exchanged::ClientNotification(v.clone()),
        (true, false) => Exchanged::Response(v.clone()),
    }
}

/// A message the server sent, which already passed [`message`], by its shape.
fn taken(v: &Value) -> Exchanged {
    match (v.get("id").is_some(), v.get("method").is_some()) {
        (true, true) => Exchanged::ServerRequest(v.clone()),
        (false, _) => Exchanged::Notification(v.clone()),
        (true, false) => Exchanged::Reply(v.clone()),
    }
}

/// What the client took while it waited for a response.
enum Awaited {
    Reply(Value),
    /// A form request from the server.
    Request(Value),
}

#[derive(Debug, Clone)]
pub enum Reply {
    Ok(Value),
    ToolError(Value),
    RpcError(Value),
}

impl Reply {
    /// True for a result only: a tool error and a protocol (JSON-RPC) error are both failures.
    pub fn is_ok(&self) -> bool {
        matches!(self, Reply::Ok(_))
    }
    pub fn code(&self) -> Option<&str> {
        match self {
            Reply::ToolError(v) => v["code"].as_str(),
            _ => None,
        }
    }
    pub fn ok(self) -> Value {
        match self {
            Reply::Ok(v) => v,
            other => panic!("expected a result, got {other:?}"),
        }
    }
}

/// Everything a server wrote, from [`McpClient::finish`].
#[derive(Debug, Clone)]
pub struct Transcript {
    /// Its exit code (`None` when killed by a signal).
    pub code: Option<i32>,
    /// Every stdout line, in arrival order, each ended by `\n`.
    pub stdout: String,
    /// Its stderr (empty when it was not piped).
    pub stderr: String,
}

/// Each of `hidden` that one of `channels` (a name and its text) holds, as `{name}: {hidden}`,
/// in channel order; empty when every channel is clean.
pub fn exposed(hidden: &[&str], channels: &[(&str, &str)]) -> Vec<String> {
    let mut out = Vec::new();
    for (name, text) in channels {
        for s in hidden {
            if text.contains(s) {
                out.push(format!("{name}: {s}"));
            }
        }
    }
    out
}

/// Each of `hidden` in what a server wrote (`t`: its raw stdout and its stderr) or in
/// `project`'s daemon log (`.rdy/run/daemon.log`, which a detached daemon's stdout and stderr
/// go to), as `{channel}: {hidden}`. Read it after the server and the daemon have exited and
/// before the project is removed. A missing log reads as empty.
pub fn exposed_outputs(hidden: &[&str], t: &Transcript, project: &Path) -> Vec<String> {
    let log = rdy_daemon::RunDir::of_project(project).log_file();
    let log = match std::fs::read(&log) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => panic!("{}: {e}", log.display()),
    };
    exposed(
        hidden,
        &[
            ("mcp stdout", &t.stdout),
            ("mcp stderr", &t.stderr),
            ("daemon.log", &log),
        ],
    )
}

/// Why a bounded session failed. A bounded session never panics: each failure is one of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpFailure {
    /// The server could not be started, or a pipe or a worker channel failed (the server
    /// closed its input or its output, for example).
    Io,
    /// A line that is not JSON, not UTF-8, not ended by LF, or not a JSON-RPC message of the
    /// expected shape.
    Protocol,
    /// The session's stdout and stderr together passed the byte cap.
    OutputLimit,
    /// An operation passed its hang guard.
    Deadline,
    /// The server or a worker could not be stopped, reaped or joined.
    Cleanup,
}

/// What the stdout drain hands the client. Only a bounded session's drains send anything but
/// lines.
enum Incoming {
    Line(String),
    /// A line that is not UTF-8, or bytes with no LF before the end of stdout.
    Invalid,
    /// The session's output passed its cap.
    Overflow,
    /// Stdout ended, or could not be read.
    Closed,
}

/// A bounded session's byte cap: stdout and stderr together, counted as they are read, before
/// any buffer grows.
struct Bound {
    max: usize,
    count: AtomicUsize,
    over: AtomicBool,
}

impl Bound {
    /// Counts `n` more bytes; false (and the cap marked as passed) once the total passes `max`.
    fn admit(&self, n: usize) -> bool {
        let before = self.count.fetch_add(n, Ordering::SeqCst);
        if before.saturating_add(n) > self.max {
            self.over.store(true, Ordering::SeqCst);
            return false;
        }
        true
    }

    fn passed(&self) -> bool {
        self.over.load(Ordering::SeqCst)
    }
}

/// The environment variable that makes a command a scripted stub child
/// (`platform::child_fixture::MODE_ENV`; the fixture exists only in a test build).
const STUB_MODE_ENV: &str = "RDY_QA_CHILD_FIXTURE";
/// The bytes libtest writes to a stub child's stdout before the entry test runs
/// (`platform::child_fixture::BANNER`).
const STUB_BANNER: &[u8] = b"\nrunning 1 test\n";

/// How long a bounded session's stop waits for each worker to end once the server's process
/// group is killed: a hang guard.
const JOIN_GUARD: Duration = DEADLINE;

/// How long a failure caused by the end of the server's stdout waits to observe the server's
/// termination before it reports (a hang guard, never a delay: it returns at the exit).
const EXIT_OBSERVE: Duration = Duration::from_secs(5);

/// The words of a `CRITICAL` failure that the server's stdout or stdin ended (the server is gone),
/// as opposed to a deadline passing with the server still there.
pub const SERVER_GONE: [&str; 2] = ["closed its input", "closed its output"];

/// How many bytes of the server's stderr a `CRITICAL` failure shows, from its end.
const CRITICAL_STDERR_TAIL: usize = 2048;

pub struct McpClient {
    child: Child,
    writer: Sender<String>,
    written: Receiver<bool>,
    writer_thread: Option<JoinHandle<()>>,
    lines: Receiver<Incoming>,
    /// The child's stderr, drained on a thread (a child started with a piped stderr only;
    /// empty otherwise).
    stderr: Arc<Mutex<String>>,
    stderr_drain: Option<JoinHandle<()>>,
    /// Every line the child wrote to stdout, as it came: replies, notifications, and lines
    /// that are not JSON-RPC at all (which `recv` skips). `None` for a client that does not
    /// keep its output (a long run would grow it without bound).
    stdout: Option<Arc<Mutex<String>>>,
    stdout_drain: Option<JoinHandle<()>>,
    pending: Vec<Value>,
    /// The notifications (lines with a `method` and no `id`) received, in arrival order (ib10).
    notifications: Vec<Value>,
    /// The server's reply to `initialize`.
    init: Value,
    next: u64,
    calls: usize,
    latencies: Vec<(String, Duration)>,
    /// A bounded session's cap; `None` for the unlimited clients the tests and perf use.
    bound: Option<Arc<Bound>>,
    /// A bounded session's per-operation hang guard.
    budget: Duration,
    /// The server's PID, which the tests check for a reaped server.
    #[cfg_attr(not(test), allow(dead_code))]
    pid: u32,
    /// A bounded session's process group (its server leads it); `None` for the others.
    group: Option<platform::ProcessGroup>,
    /// A bounded session that was stopped: its group killed, its child reaped, its workers
    /// joined.
    stopped: bool,
    /// An eliciting session's state; `None` for every other session, which records nothing.
    eliciting: Option<Eliciting>,
    /// Sends every call's arguments unchanged ([`McpClient::raw`]). Otherwise a call with no
    /// `kungfu` key carries the session's real value for its tool ([`KungfuValues`]).
    raw: bool,
    /// The connection's actor and run, once a successful `rdy_session` or a `_meta` claim states
    /// them. A call before it has no session, so the server checks no value.
    claim: Option<SessionKey>,
    /// The values real instructions replies delivered, per actor and run.
    kungfu: BTreeMap<SessionKey, KungfuValues>,
    /// The project whose secret gives each owned call its value ([`McpClient::derived`]), in
    /// place of a load.
    derived: Option<PathBuf>,
}

/// An actor and its optional run.
pub type SessionKey = (String, Option<String>);

/// The tool that delivers rulesets and their values.
pub const INSTRUCTIONS_TOOL: &str = "rdy_instructions";

/// The words before an owner's value in its line.
const OWNER_MARK: &str = "pass kungfu: \"";
/// The words between an owner's value and its tools.
const TOOLS_MARK: &str = "\". Tools: ";
/// The words before a stored ruleset's value in its line.
const STORED_MARK: &str = "Kungfu: ";

/// Whether the server checks a value on `tool`: its ruleset owns it.
pub fn owned(tool: &str) -> bool {
    rdy_engine::kungfu::policy(tool)
        .and_then(|p| p.ruleset)
        .and_then(|r| r.strip_prefix("rdy:"))
        .and_then(rdy_engine::kungfu::owner)
        .is_some()
}

/// One session's kungfu values, read from the lines that real instructions replies delivered. A
/// test client learns them from a full `rdy_instructions` call for its actor and run; nothing
/// here derives or invents a value.
#[derive(Clone, Debug, Default)]
pub struct KungfuValues {
    /// Each owned tool's value, from its owner's line.
    tools: BTreeMap<String, String>,
    /// Each delivered ruleset's value, by its load handle.
    handles: BTreeMap<String, String>,
    /// The handles a reply delivered without a request: they arrive on every reply.
    required: BTreeSet<String>,
}

/// The handle every reply delivers.
const BOOTSTRAP: &str = "rdy:bootstrap";

/// The load handles `args` of an instructions call name, and whether it asks for every built-in.
fn requested(args: &Value) -> (Vec<String>, bool) {
    let load = args["load"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    (load, args["full"] == json!(true))
}

/// Whether the delivered `handle` is what the load id `id` names: itself, or its bare doc id.
fn names(id: &str, handle: &str) -> bool {
    id == handle || handle.strip_suffix(id).is_some_and(|h| h.ends_with(':'))
}

impl KungfuValues {
    /// The arguments of the full instructions call that delivers every built-in owner's value,
    /// with the values already known that it delivers again, so the reload counts no miss.
    pub fn load_args(&self) -> Value {
        let mut a = json!({"full": true});
        self.supply(INSTRUCTIONS_TOOL, &mut a);
        a
    }

    /// The values in `reply`, an instructions reply's value ([`KungfuValues::learn`]).
    pub fn from_reply(reply: &Value) -> KungfuValues {
        let mut k = KungfuValues::default();
        k.learn(reply);
        k
    }

    /// Learns every value line in `reply`: an instructions reply, or any JSON holding one. Its
    /// rows name each value's ruleset.
    pub fn learn(&mut self, reply: &Value) {
        self.learn_call(&Value::Null, reply);
    }

    /// [`KungfuValues::learn`] for the reply to an instructions call with `args`: a ruleset it
    /// delivered unasked is required, and arrives on every reply.
    pub fn learn_call(&mut self, args: &Value, reply: &Value) {
        let (load, full) = requested(args);
        let asked = |h: &str| {
            !args.is_object() || load.iter().any(|l| names(l, h)) || (full && h.starts_with("rdy:"))
        };
        self.walk(reply, &mut |k, handle, value| {
            k.handles.insert(handle.to_string(), value.to_string());
            if !asked(handle) {
                k.required.insert(handle.to_string());
            }
        });
    }

    fn walk(&mut self, v: &Value, on_row: &mut dyn FnMut(&mut Self, &str, &str)) {
        match v {
            // a tool result's text holds the reply's JSON
            Value::String(s) => match serde_json::from_str::<Value>(s) {
                Ok(inner @ (Value::Object(_) | Value::Array(_))) => self.walk(&inner, on_row),
                _ => {
                    self.learn_text(s);
                }
            },
            Value::Array(a) => a.iter().for_each(|v| self.walk(v, on_row)),
            Value::Object(m) => {
                if let (Some(handle), Some(text)) = (m.get("ruleset"), m.get("text"))
                    && let (Some(handle), Some(text)) = (handle.as_str(), text.as_str())
                {
                    if let Some(value) = self.learn_text(text) {
                        on_row(self, handle, &value);
                    }
                    return;
                }
                m.values().for_each(|v| self.walk(v, on_row));
            }
            _ => {}
        }
    }

    /// Learns the owner lines of `text`; the last value line it holds, if any.
    fn learn_text(&mut self, text: &str) -> Option<String> {
        let value_at = |at: usize| {
            text.get(at..at + rdy_engine::kungfu::VALUE_BYTES)
                .filter(|v| rdy_engine::kungfu::is_value(v))
        };
        let mut last = None;
        for (i, _) in text.match_indices(OWNER_MARK) {
            let at = i + OWNER_MARK.len();
            let Some(value) = value_at(at) else { continue };
            let rest = &text[at + value.len()..];
            let Some(tools) = rest.strip_prefix(TOOLS_MARK) else {
                continue;
            };
            let tools = tools.split(['.', '\n']).next().unwrap_or_default();
            for tool in tools.split(", ").filter(|t| !t.is_empty()) {
                self.tools.insert(tool.to_string(), value.to_string());
            }
            last = Some(value.to_string());
        }
        for (i, _) in text.match_indices(STORED_MARK) {
            if let Some(value) = value_at(i + STORED_MARK.len()) {
                last = Some(value.to_string());
            }
        }
        last
    }

    /// The value learned for `tool`, if its owner's line was delivered.
    pub fn value(&self, tool: &str) -> Option<&str> {
        self.tools.get(tool).map(String::as_str)
    }

    /// The value learned for the ruleset `handle`, if a row of it was delivered.
    pub fn of(&self, handle: &str) -> Option<&str> {
        self.handles.get(handle).map(String::as_str)
    }

    /// Every value learned, by handle order.
    pub fn values(&self) -> Vec<String> {
        let all: BTreeSet<&String> = self.handles.values().chain(self.tools.values()).collect();
        all.into_iter().cloned().collect()
    }

    /// The values an instructions call with `args` passes: those of the rulesets it delivers
    /// again, as a careful agent passes them. A value of a ruleset the call does not deliver
    /// would be unmatched, which makes the rulesets it asks for wrong (O10).
    pub fn for_load(&self, args: &Value) -> Vec<String> {
        let (load, full) = requested(args);
        let out: BTreeSet<&String> = self
            .handles
            .iter()
            .filter(|(h, _)| {
                h.as_str() == BOOTSTRAP
                    || self.required.contains(*h)
                    || load.iter().any(|l| names(l, h))
                    || (full && h.starts_with("rdy:"))
            })
            .map(|(_, v)| v)
            .collect();
        out.into_iter().cloned().collect()
    }

    /// Whether no owner's line was learned yet.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Adds the learned value to `args` when it is an object with no `kungfu` key: `tool`'s value,
    /// or for `rdy_instructions` the values of the rulesets it delivers again
    /// ([`KungfuValues::for_load`]). An explicit value stays, null included.
    pub fn supply(&self, tool: &str, args: &mut Value) {
        if !args.is_object() || args.get("kungfu").is_some() {
            return;
        }
        if tool == INSTRUCTIONS_TOOL {
            let list = self.for_load(args);
            if !list.is_empty() {
                args["kungfu"] = json!(list);
            }
        } else if let Some(v) = self.value(tool) {
            args["kungfu"] = json!(v);
        }
    }
}

/// The value a session of `actor` and `run` holds for `tool` in the project at `dir`, derived
/// from that project's own secret as the server derives it. Only for a check where a delivery
/// would change the case under test (a value the session was never delivered); every other test
/// loads its value with a real instructions call. A tool with no owner fails the test.
pub fn derived_value(dir: &Path, actor: &str, run: Option<&str>, tool: &str) -> String {
    let name = rdy_engine::kungfu::policy(tool)
        .and_then(|p| p.ruleset)
        .and_then(|r| r.strip_prefix("rdy:"))
        .unwrap_or_else(|| panic!("{tool} has no owner"));
    let text = rdy_engine::kungfu_session::builtin_text(name).expect("a built-in ruleset");
    let values = rdy_engine::kungfu_session::SessionValues::open(&dir.join(".rdy"))
        .expect("the project's kungfu secret");
    let caller = rdy_engine::instructions::Caller {
        actor: actor.to_string(),
        run: run.map(str::to_string),
    };
    values.value(&caller, text)
}

/// The values a test learned per claim, for clients that send requests themselves (HTTP). Each
/// claim's values come from one real full instructions call under that claim, made by the
/// caller when [`KungfuCache::load_for`] asks for it; nothing here derives a value.
#[derive(Debug, Default)]
pub struct KungfuCache(Mutex<BTreeMap<Option<SessionKey>, KungfuValues>>);

impl KungfuCache {
    fn map(&self) -> std::sync::MutexGuard<'_, BTreeMap<Option<SessionKey>, KungfuValues>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The arguments of the full instructions call to make under `meta`'s claim before `tool`
    /// is called with `args`: `None` when `tool` is not owned, `args` already has a `kungfu`
    /// key, or the claim's value for `tool` is known.
    pub fn load_for(&self, tool: &str, args: &Value, meta: &Value) -> Option<Value> {
        let has_value = args.as_object()?.contains_key("kungfu");
        if !owned(tool) || has_value {
            return None;
        }
        let map = self.map();
        let known = map.get(&meta_key(meta));
        if known.is_some_and(|k| k.value(tool).is_some()) {
            return None;
        }
        Some(known.cloned().unwrap_or_default().load_args())
    }

    /// Learns the value lines of `reply`, the reply to the full instructions call that
    /// [`KungfuCache::load_for`] asked for under `meta`'s claim.
    pub fn learn(&self, meta: &Value, reply: &Value) {
        self.learn_call(meta, &json!({"full": true}), reply);
    }

    /// Learns the value lines of `reply`, the reply to an instructions call with `args` under
    /// `meta`'s claim ([`KungfuValues::learn_call`]).
    pub fn learn_call(&self, meta: &Value, args: &Value, reply: &Value) {
        self.map()
            .entry(meta_key(meta))
            .or_default()
            .learn_call(args, reply);
    }

    /// Adds `meta`'s claim's learned value for `tool` to `args` ([`KungfuValues::supply`]).
    pub fn supply(&self, tool: &str, args: &mut Value, meta: &Value) {
        if let Some(k) = self.map().get(&meta_key(meta)) {
            k.supply(tool, args);
        }
    }
}

/// The actor and run a request's `_meta` states, if it states an actor.
pub fn meta_key(meta: &Value) -> Option<SessionKey> {
    let actor = meta["rdy/actor"].as_str()?.to_string();
    let run = meta["rdy/run"].as_str().map(str::to_string);
    Some((actor, run))
}

/// D-6XAC2: `rdy mcp --describe <name>` of the binary under test, parsed: one tool's full help.
/// The binary's help is fixed, so each name is read once per process. A refusal fails the test.
pub fn tool_help(name: &str) -> Value {
    static HELP: std::sync::OnceLock<Mutex<std::collections::BTreeMap<String, Value>>> =
        std::sync::OnceLock::new();
    let cache = HELP.get_or_init(Default::default);
    let key = format!("{}\n{name}", crate::fixtures::rdy_bin().display());
    if let Some(v) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        return v.clone();
    }
    let mut cmd = crate::fixtures::rdy_command();
    cmd.args(["mcp", "--describe", name]);
    let out = crate::fixtures::output_within(&mut cmd, DEADLINE)
        .unwrap_or_else(|e| panic!("rdy mcp --describe {name}: {e}"));
    assert!(
        out.status.success(),
        "rdy mcp --describe {name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("rdy mcp --describe {name} printed no JSON: {e}"));
    cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, v.clone());
    v
}

impl Drop for McpClient {
    fn drop(&mut self) {
        if let (Some(group), false) = (&self.group, self.stopped) {
            let _ = group.kill();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Reads the server's stdout in chunks and hands each LF-ended line to `tx`.
///
/// Unlimited (`bound` is `None`), as before: invalid UTF-8 becomes a line that fails to parse,
/// CR and LF are trimmed, and bytes left at the end count as a last line. Bounded: each chunk
/// is counted before it is kept, a line that is not UTF-8 or bytes with no LF at the end are
/// [`Incoming::Invalid`], passing the cap is [`Incoming::Overflow`], and the end of stdout is
/// [`Incoming::Closed`].
///
/// A scripted stub child (a `strip` stream) starts with the bytes libtest writes before its entry
/// test runs ([`STUB_BANNER`]). They are dropped before anything is counted or kept, so a stub's
/// stdout holds only its own bytes and the cap counts only those.
fn read_lines(
    mut out: impl Read,
    tx: &Sender<Incoming>,
    raw: Option<&Arc<Mutex<String>>>,
    bound: Option<&Bound>,
    strip: bool,
) {
    let deliver = |line: &[u8]| -> bool {
        let text = match bound {
            None => String::from_utf8_lossy(line)
                .trim_end_matches(['\r', '\n'])
                .to_string(),
            Some(_) => match std::str::from_utf8(line) {
                Ok(t) => t.strip_suffix('\n').unwrap_or(t).to_string(),
                Err(_) => {
                    let _ = tx.send(Incoming::Invalid);
                    return false;
                }
            },
        };
        if let Some(raw) = raw {
            let mut all = raw.lock().unwrap_or_else(|e| e.into_inner());
            all.push_str(&text);
            all.push('\n');
        }
        tx.send(Incoming::Line(text)).is_ok()
    };
    let mut partial: Vec<u8> = Vec::new();
    let mut scanned = 0;
    let mut buf = [0u8; 8192];
    // the first bytes of a stub's stdout, until they are known to be the banner or not
    let mut head: Option<Vec<u8>> = strip.then(Vec::new);
    loop {
        let n = match out.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let kept: Option<Vec<u8>> = match head.as_mut() {
            None => None,
            Some(h) => {
                h.extend_from_slice(&buf[..n]);
                if h.starts_with(STUB_BANNER) {
                    let rest = h[STUB_BANNER.len()..].to_vec();
                    head = None;
                    Some(rest)
                } else if STUB_BANNER.starts_with(h) {
                    continue;
                } else {
                    let all = std::mem::take(h);
                    head = None;
                    Some(all)
                }
            }
        };
        let data: &[u8] = kept.as_deref().unwrap_or(&buf[..n]);
        if data.is_empty() {
            continue;
        }
        if let Some(b) = bound
            && !b.admit(data.len())
        {
            let _ = tx.send(Incoming::Overflow);
            return;
        }
        partial.extend_from_slice(data);
        while let Some(at) = partial[scanned..].iter().position(|&c| c == b'\n') {
            let line: Vec<u8> = partial.drain(..=scanned + at).collect();
            scanned = 0;
            if !deliver(&line) {
                return;
            }
        }
        scanned = partial.len();
    }
    // a stream that ended inside the first bytes: they are its output
    if let Some(h) = head.take() {
        partial.extend_from_slice(&h);
    }
    match bound {
        None => {
            if !partial.is_empty() {
                deliver(&partial);
            }
        }
        Some(_) => {
            if !partial.is_empty() {
                let _ = tx.send(Incoming::Invalid);
            }
            let _ = tx.send(Incoming::Closed);
        }
    }
}

/// Reads the server's stderr into `sink`. Unlimited, as before: bytes that are not UTF-8 become
/// U+FFFD. Bounded: each chunk is counted before it is kept, and passing the cap is sent to the
/// client as [`Incoming::Overflow`]. The stream must be UTF-8: a character may be split across
/// reads, but bytes that can never be UTF-8, or a character cut off at the end, are sent as
/// [`Incoming::Invalid`] (the rest is still read and counted, but not kept).
fn read_stderr(
    mut err: impl Read,
    sink: &Mutex<String>,
    bound: Option<(&Bound, &Sender<Incoming>)>,
) {
    let keep = |text: &str| {
        sink.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_str(text)
    };
    let mut buf = [0u8; 4096];
    // the start of a character that the last read cut off: at most three bytes
    let mut carry: Vec<u8> = Vec::new();
    let mut invalid = false;
    loop {
        let n = match err.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let Some((b, tx)) = bound else {
            keep(&String::from_utf8_lossy(&buf[..n]));
            continue;
        };
        if !b.admit(n) {
            let _ = tx.send(Incoming::Overflow);
            return;
        }
        if invalid {
            continue;
        }
        carry.extend_from_slice(&buf[..n]);
        let (valid, rest) = match std::str::from_utf8(&carry) {
            Ok(text) => (text.len(), false),
            // a character that the next read may complete
            Err(e) if e.error_len().is_none() => (e.valid_up_to(), false),
            Err(_) => (0, true),
        };
        if rest {
            invalid = true;
            carry.clear();
            let _ = tx.send(Incoming::Invalid);
            continue;
        }
        if let Ok(text) = std::str::from_utf8(&carry[..valid]) {
            keep(text);
        }
        carry.drain(..valid);
    }
    if let Some((_, tx)) = bound
        && !invalid
        && !carry.is_empty()
    {
        let _ = tx.send(Incoming::Invalid);
    }
}

/// Waits at most `guard` for the thread `h` to end, then joins it; false when it did not end
/// in time (it is left running) or it panicked.
fn join_within(h: JoinHandle<()>, guard: Duration) -> bool {
    let end = Instant::now() + guard;
    while !h.is_finished() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    h.join().is_ok()
}

/// The [`Reply`] in a `tools/call` response `v`. Lenient (the unlimited clients): a missing
/// text reads as `null`. Strict (a bounded session, whose `v` already passed [`message`]): an
/// `error` is a JSON-RPC error object, and a `result` is a tool result whose content blocks
/// each have their type's required fields, whose first block is text, whose `isError` (when
/// given) is a boolean and whose `structuredContent` (when given) is an object; `None`
/// otherwise.
fn decode_reply(v: &Value, strict: bool) -> Option<Reply> {
    if let Some(error) = v.get("error") {
        if strict && !rpc_error(error) {
            return None;
        }
        return Some(Reply::RpcError(error.clone()));
    }
    let result = &v["result"];
    if strict && !tool_result(result) {
        return None;
    }
    let text = result["content"][0]["text"].as_str().unwrap_or("null");
    let is_error = match result.get("isError") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(other) => other == &json!(true),
    };
    let body: Value = serde_json::from_str(text).unwrap_or(Value::String(text.to_string()));
    Some(if is_error {
        Reply::ToolError(body)
    } else {
        Reply::Ok(body)
    })
}

/// Whether `v` holds the string field `key`.
fn has_str(v: &Value, key: &str) -> bool {
    v.get(key).is_some_and(Value::is_string)
}

/// Whether `v` holds the object field `key`.
fn has_object(v: &Value, key: &str) -> bool {
    v.get(key).is_some_and(Value::is_object)
}

/// Whether `e` is a JSON-RPC error object: an integer `code` and a string `message`.
fn rpc_error(e: &Value) -> bool {
    e.is_object() && (e["code"].is_i64() || e["code"].is_u64()) && has_str(e, "message")
}

/// Whether `r` is a `tools/call` result: a non-empty `content` array of well-formed blocks, the
/// first of them text, with an optional boolean `isError` and an optional object
/// `structuredContent`.
fn tool_result(r: &Value) -> bool {
    let Some(content) = r.get("content").and_then(Value::as_array) else {
        return false;
    };
    r.is_object()
        && content.first().is_some_and(|c| c["type"] == "text")
        && content.iter().all(content_block)
        && r.get("isError").is_none_or(Value::is_boolean)
        && r.get("structuredContent").is_none_or(Value::is_object)
}

/// Whether `c` is an MCP content block with its type's required fields: `text`, `image` and
/// `audio` (base64 `data` and `mimeType`), `resource_link` (`uri` and `name`) or `resource`
/// (a `resource` with a `uri` and its `text` or `blob`).
fn content_block(c: &Value) -> bool {
    match c.get("type").and_then(Value::as_str) {
        Some("text") => has_str(c, "text"),
        Some("image" | "audio") => has_str(c, "data") && has_str(c, "mimeType"),
        Some("resource_link") => has_str(c, "uri") && has_str(c, "name"),
        Some("resource") => {
            let r = &c["resource"];
            has_object(c, "resource")
                && has_str(r, "uri")
                && (has_str(r, "text") || has_str(r, "blob"))
        }
        _ => false,
    }
}

/// Whether `r` is an `initialize` result: a `protocolVersion`, a `capabilities` object and a
/// `serverInfo` with its `name` and `version`.
fn initialize_result(r: &Value) -> bool {
    let info = &r["serverInfo"];
    has_str(r, "protocolVersion")
        && has_object(r, "capabilities")
        && has_str(info, "name")
        && has_str(info, "version")
}

/// One line of a bounded session's stdout as a JSON-RPC 2.0 message the client accepts: a
/// response (a number or string `id` and exactly one of `result` and `error`) or a
/// notification (a string `method` and no `id`). A request from the server is refused: the
/// client answers none, except a form (`elicitation/create` with a number or string `id` and
/// object `params`) while an elicited call waits (`forms`). Anything else is
/// [`McpFailure::Protocol`].
fn message(line: &str, forms: bool) -> Result<Value, McpFailure> {
    let v: Value = serde_json::from_str(line).map_err(|_| McpFailure::Protocol)?;
    if !v.is_object() || v["jsonrpc"] != "2.0" {
        return Err(McpFailure::Protocol);
    }
    let response = match (v.get("id"), v.get("method")) {
        (Some(id), Some(method)) => {
            forms
                && (id.is_number() || id.is_string())
                && method == "elicitation/create"
                && v.get("params").is_some_and(Value::is_object)
                && v.get("result").is_none()
                && v.get("error").is_none()
        }
        (Some(id), None) => {
            (id.is_number() || id.is_string())
                && v.get("result").is_some() != v.get("error").is_some()
        }
        (None, Some(method)) => {
            method.is_string()
                && v.get("params")
                    .is_none_or(|p| p.is_object() || p.is_array())
        }
        _ => false,
    };
    if response {
        Ok(v)
    } else {
        Err(McpFailure::Protocol)
    }
}

/// Whether `v`, a message still queued when a bounded session finishes, may be left there: a
/// notification only. The session sends one request at a time and takes its response before
/// the next, so a response left over answers no request. It fails whatever its body: a
/// malformed error or result, and a well-formed one, alike.
fn leftover_ok(v: &Value) -> bool {
    v.get("id").is_none()
}

impl McpClient {
    pub fn start(project: &Path) -> McpClient {
        McpClient::start_with_env(project, &[])
    }

    /// `rdy mcp --no-daemon --project <project>`: the in-process stdio server, no daemon.
    pub fn start_with_env(project: &Path, env: &[(&str, &str)]) -> McpClient {
        let mut cmd = crate::fixtures::rdy_command();
        cmd.args(["mcp", "--no-daemon", "--project"])
            .arg(project)
            .envs(env.iter().copied())
            .stderr(Stdio::piped());
        McpClient::launch_with(cmd, false)
    }

    /// `rdy mcp --no-daemon --project <project> <args>` with the person's places in `home` (the
    /// user config lives at `<home>/.config/rdy/config.yaml`): the in-process stdio server, with
    /// extra flags such as `--tools core`.
    pub fn start_with_args(project: &Path, home: &Path, args: &[&str]) -> McpClient {
        let mut cmd = McpClient::isolated_command(project, home);
        cmd.args(args);
        McpClient::launch_with(cmd, false)
    }

    /// `start` with the person's places in `home`: `HOME`, `USERPROFILE`, `XDG_CONFIG_HOME` and
    /// `APPDATA` all point there, so a tool that reads the person layer (`<home>/.rdy/meta`) or
    /// the user config never reads the real ones.
    pub fn start_isolated(project: &Path, home: &Path) -> McpClient {
        McpClient::launch_with(McpClient::isolated_command(project, home), false)
    }

    /// The command of [`McpClient::start_isolated`].
    pub(crate) fn isolated_command(project: &Path, home: &Path) -> Command {
        let mut cmd = crate::fixtures::rdy_command();
        crate::fixtures::isolate_person(&mut cmd, home, &home.join(".config"));
        cmd.args(["mcp", "--no-daemon", "--project"])
            .arg(project)
            .stderr(Stdio::piped());
        cmd
    }

    /// `start_with_env` with the child's stderr kept, for a check of everything the server
    /// writes ([`McpClient::finish`]).
    pub fn start_capturing(project: &Path, env: &[(&str, &str)]) -> McpClient {
        let mut cmd = crate::fixtures::rdy_command();
        cmd.args(["mcp", "--no-daemon", "--project"])
            .arg(project)
            .envs(env.iter().copied())
            .stderr(Stdio::piped());
        McpClient::launch(cmd)
    }

    /// `start_proxy_at` that keeps every line the proxy writes, for [`McpClient::finish`].
    pub fn start_proxy_capturing(dir: &Path, env: &[(String, String)]) -> McpClient {
        McpClient::launch(McpClient::proxy_command(dir, env))
    }

    /// `rdy mcp --project <s.dir>` as `s`'s human: the proxy to the project's daemon, which it
    /// starts if none runs (`Served` stops it at drop). Its stderr is kept for `wait_exit`.
    pub fn start_proxy(s: &Served) -> McpClient {
        McpClient::start_proxy_at(s.dir.path(), &s.env_pairs())
    }

    /// `start_proxy` with extra flags such as `--tools core`.
    pub fn start_proxy_with_args(s: &Served, args: &[&str]) -> McpClient {
        let mut cmd = McpClient::proxy_command(s.dir.path(), &s.env_pairs());
        cmd.args(args);
        McpClient::launch_with(cmd, false)
    }

    /// `start_proxy` for a caller that cannot hold the `Served` (a worker thread that outlives
    /// its borrow): the project's directory and the human's environment (`Served::env_pairs`).
    pub fn start_proxy_at(dir: &Path, env: &[(String, String)]) -> McpClient {
        McpClient::launch_with(McpClient::proxy_command(dir, env), false)
    }

    /// `cmd` as the server in `group`, which owns it and everything it starts: `keep` is as for
    /// [`McpClient::launch`] (true) or `start_proxy_at` (false).
    pub fn launch_in(cmd: Command, keep: bool, group: &platform::ProcessGroup) -> McpClient {
        let mut c = McpClient::spawn_session(cmd, keep, None, Some(group)).expect("spawn rdy mcp");
        McpClient::initialize(&mut c);
        c
    }

    pub(crate) fn proxy_command(dir: &Path, env: &[(String, String)]) -> Command {
        let mut cmd = crate::fixtures::rdy_command();
        cmd.args(["mcp", "--project"])
            .arg(dir)
            .env_remove("RDY_ACTOR")
            .env_remove("RDY_RUN")
            .env_remove("RDY_NO_DAEMON")
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stderr(Stdio::piped());
        cmd
    }

    /// Starts `cmd` as the server and initializes it, keeping every line it writes for
    /// [`McpClient::finish`]. `cmd` sets its own stderr: piped to keep it, null to drop it. A
    /// test may launch a stub server this way.
    pub fn launch(cmd: Command) -> McpClient {
        McpClient::launch_with(cmd, true)
    }

    fn launch_with(cmd: Command, keep: bool) -> McpClient {
        let mut c = McpClient::spawn_session(cmd, keep, None, None).expect("spawn rdy mcp");
        McpClient::initialize(&mut c);
        c
    }

    fn initialize(c: &mut McpClient) {
        let id = c.next_id();
        c.send(&McpClient::initialize_request(id));
        c.init = c.recv(id, DEADLINE);
        c.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    }

    /// The `initialize` request with `id`.
    fn initialize_request(id: u64) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "initialize",
            "params": {"protocolVersion": PROTOCOL_VERSION, "capabilities": {}, "clientInfo": {"name": "rdy-qa", "version": "0"}}})
    }

    /// Starts `cmd` with piped stdin and stdout and starts the workers: the stdout drain, the
    /// stderr drain (when `cmd` pipes stderr) and the stdin writer. A bounded session counts
    /// both streams against `bound` and sends its stderr overflow to the client.
    fn spawn_session(
        mut cmd: Command,
        keep: bool,
        bound: Option<Arc<Bound>>,
        shared: Option<&platform::ProcessGroup>,
    ) -> std::io::Result<McpClient> {
        // a bounded session owns its server's group; a shared group owns it for a world
        let group = bound
            .is_some()
            .then(platform::ProcessGroup::new)
            .transpose()?;
        // a scripted stub child is a test executable: libtest writes its banner first
        let stub = cmd
            .get_envs()
            .any(|(key, value)| key == STUB_MODE_ENV && value.is_some());
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = match group.as_ref().or(shared) {
            Some(g) => g.spawn(&mut cmd)?,
            None => cmd.spawn()?,
        };
        // the command holds no pipe end of the child's, but it is not needed any more
        drop(cmd);
        let pid = child.id();
        // a worker that cannot start: the server is stopped and reaped, and the error returned
        let abandon = |child: &mut Child, e: std::io::Error| {
            if let Some(group) = &group {
                let _ = group.kill();
            }
            let _ = child.kill();
            let _ = child.wait();
            e
        };
        let (Some(out), Some(mut stdin)) = (child.stdout.take(), child.stdin.take()) else {
            let e = std::io::Error::other("the server's stdin and stdout are not piped");
            return Err(abandon(&mut child, e));
        };
        let (tx, rx) = channel();
        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_drain = child.stderr.take().map(|err| {
            // drained so a full pipe never blocks the child
            let sink = stderr.clone();
            let counted = bound.clone().map(|b| (b, tx.clone()));
            std::thread::Builder::new()
                .name("rdy-qa-mcp-stderr".into())
                .spawn(move || {
                    read_stderr(err, &sink, counted.as_ref().map(|(b, tx)| (&**b, tx)));
                })
        });
        let stderr_drain = match stderr_drain.transpose() {
            Ok(h) => h,
            Err(e) => return Err(abandon(&mut child, e)),
        };
        let stdout = keep.then(|| Arc::new(Mutex::new(String::new())));
        let stdout_drain = {
            let (raw, bound) = (stdout.clone(), bound.clone());
            std::thread::Builder::new()
                .name("rdy-qa-mcp-stdout".into())
                .spawn(move || read_lines(out, &tx, raw.as_ref(), bound.as_deref(), stub))
        };
        let stdout_drain = match stdout_drain {
            Ok(h) => h,
            Err(e) => return Err(abandon(&mut child, e)),
        };
        // stdin writes happen on their own thread so a server that stops reading cannot block us
        let (wtx, wrx) = channel::<String>();
        let (dtx, drx) = channel::<bool>();
        let writer_thread = std::thread::Builder::new()
            .name("rdy-qa-mcp-stdin".into())
            .spawn(move || {
                for line in wrx {
                    let ok = writeln!(stdin, "{line}")
                        .and_then(|_| stdin.flush())
                        .is_ok();
                    if dtx.send(ok).is_err() || !ok {
                        break;
                    }
                }
            });
        let writer_thread = match writer_thread {
            Ok(h) => h,
            Err(e) => return Err(abandon(&mut child, e)),
        };
        Ok(McpClient {
            child,
            writer: wtx,
            written: drx,
            writer_thread: Some(writer_thread),
            lines: rx,
            stderr,
            stderr_drain,
            stdout,
            stdout_drain: Some(stdout_drain),
            pending: vec![],
            notifications: vec![],
            init: Value::Null,
            next: 0,
            calls: 0,
            latencies: vec![],
            bound,
            budget: DEADLINE,
            pid,
            group,
            stopped: false,
            eliciting: None,
            raw: false,
            claim: None,
            kungfu: BTreeMap::new(),
            derived: None,
        })
    }

    /// Starts `command` as a bounded session and initializes it. The server runs in a process
    /// group of its own, and its stdout and stderr together may write at most `max_output`
    /// bytes in the whole session. Every operation has the [`DEADLINE`] hang guard. Nothing
    /// panics: a failure stops the session (its stdin closed, its group killed, its child
    /// reaped, its workers joined) and is returned.
    pub fn try_launch_bounded(
        command: Command,
        max_output: usize,
    ) -> Result<McpClient, McpFailure> {
        McpClient::try_launch_inner(command, max_output).map_err(|(failure, _)| failure)
    }

    /// [`McpClient::try_launch_bounded`], with the stopped session beside a failure (for tests).
    fn try_launch_inner(
        command: Command,
        max_output: usize,
    ) -> Result<McpClient, (McpFailure, Option<Box<McpClient>>)> {
        McpClient::try_launch_as(command, max_output, None)
    }

    /// A bounded session that scripts the person's side of an elicitation: it states
    /// `revision`, takes the server's forms inside [`McpClient::try_call_elicited`] and records
    /// its whole exchange ([`McpClient::exchange`]). Its caps are [`EXCHANGE_MAX_MESSAGES`],
    /// [`EXCHANGE_MAX_BYTES`] (which also caps the server's stdout and stderr together) and
    /// [`EXCHANGE_MAX_CALLS`]; passing one is [`McpFailure::OutputLimit`]. An
    /// [`Revision::Initialize`] session sends that `initialize`; an [`Revision::Inline`] one
    /// sends none. Its clock is the real one until [`McpClient::set_clock`].
    pub fn try_launch_eliciting(
        command: Command,
        revision: Revision,
    ) -> Result<McpClient, McpFailure> {
        McpClient::try_launch_as(command, EXCHANGE_MAX_BYTES, Some(revision))
            .map_err(|(failure, _)| failure)
    }

    /// The bounded session of `command`: as before with no `revision`, or eliciting.
    fn try_launch_as(
        mut command: Command,
        max_output: usize,
        revision: Option<Revision>,
    ) -> Result<McpClient, (McpFailure, Option<Box<McpClient>>)> {
        command.stderr(Stdio::piped());
        let bound = Arc::new(Bound {
            max: max_output,
            count: AtomicUsize::new(0),
            over: AtomicBool::new(false),
        });
        let mut c = McpClient::spawn_session(command, true, Some(bound), None)
            .map_err(|_| (McpFailure::Io, None))?;
        let initialize = match &revision {
            None => Some((PROTOCOL_VERSION.to_string(), json!({}))),
            Some(Revision::Initialize {
                version,
                capabilities,
            }) => Some((version.clone(), capabilities.clone())),
            Some(Revision::Inline { .. }) => None,
        };
        // a plain bounded session may run a packaged binary of another build: its calls stay as
        // the caller wrote them
        c.raw = revision.is_none();
        c.eliciting = revision.map(|revision| Eliciting {
            revision,
            exchange: Vec::new(),
            bytes: 0,
            clock: Arc::new(Instant::now),
            asking: false,
        });
        let Some((version, capabilities)) = initialize else {
            return Ok(c);
        };
        let initialized = (|| {
            let id = c.next_id();
            let request = if c.eliciting.is_some() {
                json!({"jsonrpc": "2.0", "id": id, "method": "initialize",
                    "params": {"protocolVersion": version, "capabilities": capabilities, "clientInfo": {"name": "rdy-qa", "version": "0"}}})
            } else {
                McpClient::initialize_request(id)
            };
            let v = c.try_request(&request, id)?;
            if v.get("error").is_some() || !initialize_result(&v["result"]) {
                return Err(McpFailure::Protocol);
            }
            c.init = v;
            c.try_send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        })();
        match initialized {
            Ok(()) => Ok(c),
            Err(failure) => {
                let failure = c.fail(failure);
                Err((failure, Some(Box::new(c))))
            }
        }
    }

    /// `rdy mcp --project <s.dir>` as `s`'s human, for a bounded session: the proxy to the
    /// project's daemon, which it starts if none runs.
    pub fn proxy(s: &Served) -> Command {
        McpClient::proxy_command(s.dir.path(), &s.env_pairs())
    }

    /// Replaces an eliciting session's clock, which times the person's answer to each form.
    pub fn set_clock(&mut self, clock: Clock) {
        if let Some(e) = self.eliciting.as_mut() {
            e.clock = clock;
        }
    }

    /// Every message an eliciting session sent and took, in order; empty for another session.
    pub fn exchange(&self) -> &[Exchanged] {
        self.eliciting.as_ref().map_or(&[], |e| &e.exchange)
    }

    /// The `tools/call` request `id` of `tool` with `args`, with `extra` beside them in its
    /// params and, in an inline session, the client context in its `_meta`.
    fn call_request(&self, id: u64, tool: &str, args: Value, extra: Option<&Value>) -> Value {
        let mut params = json!({"name": tool, "arguments": args});
        if let Some(Eliciting {
            revision:
                Revision::Inline {
                    version,
                    capabilities,
                },
            ..
        }) = &self.eliciting
        {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientCapabilities": capabilities,
                "io.modelcontextprotocol/clientInfo": {"name": "rdy-qa", "version": "0"},
            });
        }
        if let Some(Value::Object(extra)) = extra {
            for (k, v) in extra {
                params[k] = v.clone();
            }
        }
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params})
    }

    /// This session with every call's arguments sent unchanged. No test value is added, so a call
    /// meets the server's check as a real client's call does.
    pub fn raw(mut self) -> McpClient {
        self.raw = true;
        self
    }

    /// This session with each owned call's value derived from the secret of `project`, as the
    /// server derives it ([`derived_value`]), in place of one a load delivered. No instructions
    /// call runs, so every reply is a fresh agent's: it still owes the reminder. For probes that
    /// pin the shapes such an agent sees.
    pub fn derived(mut self, project: &Path) -> McpClient {
        self.derived = Some(project.to_path_buf());
        self
    }

    /// `args` as a call of `tool` sends them, under the claim `meta` states or the connection's.
    /// A raw session sends them unchanged. Otherwise an owned tool's call with no `kungfu` key
    /// carries the session's value, loaded first by a real full instructions call when none is
    /// known, and an instructions call carries the values already known. A call with no claim
    /// is sent unchanged: the server checks no value there.
    pub fn prepare(&mut self, tool: &str, mut args: Value, meta: Option<&Value>) -> Value {
        if self.raw {
            return args;
        }
        let Some(key) = meta.and_then(meta_key).or_else(|| self.claim.clone()) else {
            return args;
        };
        let has_value = args.as_object().is_some_and(|m| m.contains_key("kungfu"));
        if let Some(dir) = &self.derived {
            if owned(tool) && !has_value && args.is_object() {
                args["kungfu"] = json!(derived_value(dir, &key.0, key.1.as_deref(), tool));
            }
            return args;
        }
        if owned(tool)
            && !has_value
            && args.is_object()
            && self
                .kungfu
                .get(&key)
                .is_none_or(|k| k.value(tool).is_none())
        {
            self.load_values(&key, meta);
        }
        if let Some(k) = self.kungfu.get(&key) {
            k.supply(tool, &mut args);
        }
        args
    }

    /// One real full instructions call for `key`, with `meta` when the claim is per request:
    /// its value lines are learned for that actor and run.
    fn load_values(&mut self, key: &SessionKey, meta: Option<&Value>) {
        let args = self
            .kungfu
            .get(key)
            .cloned()
            .unwrap_or_default()
            .load_args();
        let extra = meta.map(|m| json!({"_meta": m}));
        let id = self.next_id();
        let request = self.call_request(id, INSTRUCTIONS_TOOL, args, extra.as_ref());
        let v = if self.bound.is_some() || self.eliciting.is_some() {
            match self.try_request(&request, id) {
                Ok(v) => v,
                Err(_) => return,
            }
        } else {
            self.send(&request);
            self.recv(id, DEADLINE)
        };
        if let Some(result) = v.get("result") {
            let args = json!({"full": true});
            self.kungfu
                .entry(key.clone())
                .or_default()
                .learn_call(&args, result);
        }
    }

    /// After a reply to `tool` (sent with `args` and `meta`): a successful `rdy_session` or a
    /// `_meta` claim states the connection's actor and run, and an instructions reply's value
    /// lines are learned. A test that sends its own request lines calls [`McpClient::prepare`]
    /// before and this after.
    pub fn observe(&mut self, tool: &str, args: &Value, meta: Option<&Value>, reply: &Reply) {
        let Reply::Ok(out) = reply else {
            return;
        };
        let key = if tool == "rdy_session" {
            args["actor"]
                .as_str()
                .map(|a| (a.to_string(), args["run"].as_str().map(str::to_string)))
        } else {
            meta.and_then(meta_key)
        };
        if let Some(k) = &key
            && self.claim.is_none()
        {
            self.claim = Some(k.clone());
        }
        if tool == INSTRUCTIONS_TOOL
            && let Some(k) = key.or_else(|| self.claim.clone())
        {
            self.kungfu.entry(k).or_default().learn_call(args, out);
        }
    }

    /// The session's value for `tool` under the connection's claim. When none is known, a real
    /// full instructions call loads it first, in a raw session too: a raw test states the value
    /// itself. A tool with no owner, or no claim, fails the test.
    pub fn session_value(&mut self, tool: &str) -> String {
        if self.kungfu_value(tool).is_none() {
            let key = self
                .claim
                .clone()
                .expect("a session claim before its kungfu value");
            let args = self
                .kungfu
                .get(&key)
                .cloned()
                .unwrap_or_default()
                .load_args();
            let r = self.call(INSTRUCTIONS_TOOL, args);
            assert!(
                matches!(r, Reply::Ok(_)),
                "the full instructions call: {r:?}"
            );
        }
        self.kungfu_value(tool)
            .unwrap_or_else(|| panic!("the instructions delivered no value for {tool}"))
    }

    /// The connection's actor and run, once a call stated them.
    pub fn claim(&self) -> Option<&SessionKey> {
        self.claim.as_ref()
    }

    /// The values this session learned for `key`, if any.
    pub fn kungfu_values(&self, key: &SessionKey) -> Option<&KungfuValues> {
        self.kungfu.get(key)
    }

    /// The value this session learned for `tool` under its connection's claim; for a
    /// [`McpClient::derived`] session, the value derived for the claim.
    pub fn kungfu_value(&self, tool: &str) -> Option<String> {
        let key = self.claim.as_ref()?;
        if let Some(dir) = &self.derived {
            return owned(tool).then(|| derived_value(dir, &key.0, key.1.as_deref(), tool));
        }
        self.kungfu.get(key)?.value(tool).map(str::to_string)
    }

    /// The next call's id, counted; an eliciting session refuses a call past its cap.
    fn take_call(&mut self) -> Result<u64, McpFailure> {
        if self.eliciting.is_some() && self.calls >= EXCHANGE_MAX_CALLS {
            return Err(McpFailure::OutputLimit);
        }
        self.calls += 1;
        Ok(self.next_id())
    }

    /// Calls `tool` with `args` in a bounded session: the strict reply, or the failure, after
    /// which the session is stopped.
    pub fn try_call(&mut self, tool: &str, args: Value) -> Result<Reply, McpFailure> {
        let args = self.prepare(tool, args, None);
        let called = (|| {
            let id = self.take_call()?;
            let v = self.try_request(&self.call_request(id, tool, args.clone(), None), id)?;
            decode_reply(&v, true).ok_or(McpFailure::Protocol)
        })();
        if let Ok(r) = &called {
            self.observe(tool, &args, None, r);
        }
        called.map_err(|failure| self.fail(failure))
    }

    /// [`McpClient::try_call`] with `meta` as the request's `_meta`: a session stated on each
    /// request (`rdy/actor` and `rdy/run`) instead of by `rdy_session`.
    pub fn try_call_meta(
        &mut self,
        tool: &str,
        args: Value,
        meta: &Value,
    ) -> Result<Reply, McpFailure> {
        let args = self.prepare(tool, args, Some(meta));
        let extra = json!({"_meta": meta});
        let called = (|| {
            let id = self.take_call()?;
            let v =
                self.try_request(&self.call_request(id, tool, args.clone(), Some(&extra)), id)?;
            decode_reply(&v, true).ok_or(McpFailure::Protocol)
        })();
        if let Ok(r) = &called {
            self.observe(tool, &args, Some(meta), r);
        }
        called.map_err(|failure| self.fail(failure))
    }

    /// Calls `tool` with `args` in an eliciting session and lets `person` act on each form the
    /// server asks, until the call ends: the strict final reply, or the failure, after which
    /// the session is stopped.
    ///
    /// In the in-call flow, each `elicitation/create` the server sends while the call waits is
    /// given to `person` whole, and the act is sent as that request's response. In the inline
    /// flow, an `input_required` result gives `person` each `inputRequests` entry in key order,
    /// and the client retries the same call with its `requestState` and the `inputResponses`.
    /// The person's answer to a form must come within [`CONTINUATION_BOUND`] of the form on
    /// the session's clock: one at or past it is [`McpFailure::Deadline`] and is never sent.
    /// [`PersonAct::Leave`] stops the session at once: [`McpFailure::Io`], with no answer sent.
    /// A session that is not eliciting is [`McpFailure::Io`].
    pub fn try_call_elicited(
        &mut self,
        tool: &str,
        args: Value,
        person: &mut dyn FnMut(&Value) -> PersonAct,
    ) -> Result<Reply, McpFailure> {
        if self.eliciting.is_none() || self.stopped {
            return Err(McpFailure::Io);
        }
        let called = self.elicited(tool, args, person);
        if let Some(e) = self.eliciting.as_mut() {
            e.asking = false;
        }
        called.map_err(|failure| self.fail(failure))
    }

    fn elicited(
        &mut self,
        tool: &str,
        args: Value,
        person: &mut dyn FnMut(&Value) -> PersonAct,
    ) -> Result<Reply, McpFailure> {
        let args = self.prepare(tool, args, None);
        let mut extra: Option<Value> = None;
        loop {
            let id = self.take_call()?;
            let request = self.call_request(id, tool, args.clone(), extra.as_ref());
            self.try_send(&request)?;
            self.set_asking(true);
            let v = loop {
                match self.try_await(id)? {
                    Awaited::Reply(v) => break v,
                    Awaited::Request(req) => {
                        let asked = self.now();
                        let act = person(&req);
                        let result = match act {
                            PersonAct::Answer(r) => {
                                json!({"jsonrpc": "2.0", "id": req["id"], "result": r})
                            }
                            PersonAct::Error(e) => {
                                json!({"jsonrpc": "2.0", "id": req["id"], "error": e})
                            }
                            PersonAct::Leave => return Err(McpFailure::Io),
                        };
                        self.in_bound(asked)?;
                        self.try_send(&result)?;
                    }
                }
            };
            self.set_asking(false);
            let result = &v["result"];
            if v.get("error").is_some() || result["resultType"] != "input_required" {
                return decode_reply(&v, true).ok_or(McpFailure::Protocol);
            }
            let (Some(state), Some(requests)) = (
                result["requestState"].as_str(),
                result["inputRequests"].as_object(),
            ) else {
                return Err(McpFailure::Protocol);
            };
            let asked = self.now();
            let mut responses = serde_json::Map::new();
            for (key, req) in requests {
                let entry = match person(req) {
                    PersonAct::Answer(r) | PersonAct::Error(r) => r,
                    PersonAct::Leave => return Err(McpFailure::Io),
                };
                responses.insert(key.clone(), entry);
            }
            self.in_bound(asked)?;
            extra = Some(json!({"requestState": state, "inputResponses": responses}));
        }
    }

    fn set_asking(&mut self, asking: bool) {
        if let Some(e) = self.eliciting.as_mut() {
            e.asking = asking;
        }
    }

    /// The eliciting session's clock.
    fn now(&self) -> Instant {
        self.eliciting
            .as_ref()
            .map_or_else(Instant::now, |e| (e.clock)())
    }

    /// Whether an answer to a form asked at `asked` is still within [`CONTINUATION_BOUND`].
    fn in_bound(&self, asked: Instant) -> Result<(), McpFailure> {
        if self.now().saturating_duration_since(asked) >= CONTINUATION_BOUND {
            return Err(McpFailure::Deadline);
        }
        Ok(())
    }

    /// Ends a bounded session: closes its stdin, waits at most `budget` for the server to
    /// exit, then kills its process group, reaps it and joins every worker. Everything it
    /// wrote, or the failure: a server still running at `budget` is [`McpFailure::Deadline`],
    /// output past the cap at any time [`McpFailure::OutputLimit`], and a stop that fails
    /// [`McpFailure::Cleanup`].
    pub fn try_finish(mut self, budget: Duration) -> Result<Transcript, McpFailure> {
        if self.stopped || self.bound.is_none() {
            return Err(McpFailure::Io);
        }
        self.close_stdin();
        let end = Instant::now() + budget;
        let mut exited = false;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    exited = true;
                    break;
                }
                Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                Ok(None) | Err(_) => break,
            }
        }
        let code = self.stop()?;
        if !exited {
            return Err(McpFailure::Deadline);
        }
        if self.bound.as_ref().is_some_and(|b| b.passed()) {
            return Err(McpFailure::OutputLimit);
        }
        // Both drains are joined, so everything the server wrote up to the end of its stdout
        // is queued. Each line must be a JSON-RPC message, and stdout and stderr valid. Every
        // request of the session has had its response, so any response left over, set aside
        // during a call or written after the last one, answers no request: a protocol failure,
        // whether its body is well formed or not. Output past the cap still wins.
        let mut protocol = !self.pending.iter().all(leftover_ok);
        for incoming in self.lines.try_iter() {
            match incoming {
                Incoming::Line(line) => {
                    protocol |= !message(&line, false).is_ok_and(|v| leftover_ok(&v));
                }
                Incoming::Invalid => protocol = true,
                Incoming::Overflow => return Err(McpFailure::OutputLimit),
                Incoming::Closed => {}
            }
        }
        if protocol {
            return Err(McpFailure::Protocol);
        }
        let take = |m: &Arc<Mutex<String>>| m.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Ok(Transcript {
            code,
            stdout: self.stdout.as_ref().map(take).unwrap_or_default(),
            stderr: take(&self.stderr),
        })
    }

    /// Stops a bounded session after `failure`: the failure, or [`McpFailure::Cleanup`] when
    /// the stop fails.
    fn fail(&mut self, failure: McpFailure) -> McpFailure {
        match self.stop() {
            Ok(_) => failure,
            Err(cleanup) => cleanup,
        }
    }

    /// Stops a bounded session: closes its stdin, kills its process group, reaps the server
    /// and joins the writer and both drains, each within [`JOIN_GUARD`]. The server's exit
    /// code (`None` when killed by a signal, or when the session was already stopped).
    fn stop(&mut self) -> Result<Option<i32>, McpFailure> {
        if self.stopped {
            return Ok(None);
        }
        self.stopped = true;
        self.close_stdin();
        let mut clean = self.group.as_ref().is_none_or(|g| g.kill().is_ok());
        let code = match self.child.wait() {
            Ok(status) => status.code(),
            Err(_) => {
                clean = false;
                None
            }
        };
        for h in [
            self.writer_thread.take(),
            self.stdout_drain.take(),
            self.stderr_drain.take(),
        ]
        .into_iter()
        .flatten()
        {
            clean &= join_within(h, JOIN_GUARD);
        }
        if clean {
            Ok(code)
        } else {
            Err(McpFailure::Cleanup)
        }
    }

    /// Sends `request` and waits for the response with `id`, within the session's budget.
    fn try_request(&mut self, request: &Value, id: u64) -> Result<Value, McpFailure> {
        self.try_send(request)?;
        self.try_recv(id)
    }

    /// Writes one message as a line, waiting at most the session's budget for it to be taken.
    fn try_send(&mut self, v: &Value) -> Result<(), McpFailure> {
        let line = v.to_string();
        if let Some(e) = self.eliciting.as_mut()
            && !e.record(sent(v), line.len())
        {
            return Err(McpFailure::OutputLimit);
        }
        if self.writer.send(line).is_err() {
            return Err(McpFailure::Io);
        }
        match self.written.recv_timeout(self.budget) {
            Ok(true) => Ok(()),
            Ok(false) | Err(RecvTimeoutError::Disconnected) => Err(McpFailure::Io),
            Err(RecvTimeoutError::Timeout) => Err(McpFailure::Deadline),
        }
    }

    /// The JSON-RPC response with `id`, waiting at most the session's budget. Every line must
    /// be a JSON-RPC 2.0 object: a response (set aside when it has another id) or a
    /// notification (kept).
    fn try_recv(&mut self, id: u64) -> Result<Value, McpFailure> {
        match self.try_await(id)? {
            Awaited::Reply(v) => Ok(v),
            // taken only while an elicited call waits, which reads with `try_await`
            Awaited::Request(_) => Err(McpFailure::Protocol),
        }
    }

    /// [`McpClient::try_recv`], which also returns a form request from the server while an
    /// elicited call waits. A response is matched by its `id` only, never a request's: the
    /// server's request ids are its own. Each message taken is recorded in an eliciting
    /// session's exchange.
    fn try_await(&mut self, id: u64) -> Result<Awaited, McpFailure> {
        if let Some(i) = self.pending.iter().position(|v| v["id"] == json!(id)) {
            return Ok(Awaited::Reply(self.pending.remove(i)));
        }
        let forms = self.eliciting.as_ref().is_some_and(|e| e.asking);
        let end = Instant::now() + self.budget;
        loop {
            if self.bound.as_ref().is_some_and(|b| b.passed()) {
                return Err(McpFailure::OutputLimit);
            }
            let left = end.saturating_duration_since(Instant::now());
            let line = match self.lines.recv_timeout(left) {
                Ok(Incoming::Line(line)) => line,
                Ok(Incoming::Invalid) => return Err(McpFailure::Protocol),
                Ok(Incoming::Overflow) => return Err(McpFailure::OutputLimit),
                Ok(Incoming::Closed) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(McpFailure::Io);
                }
                Err(RecvTimeoutError::Timeout) => return Err(McpFailure::Deadline),
            };
            let v = message(&line, forms)?;
            if let Some(e) = self.eliciting.as_mut()
                && !e.record(taken(&v), line.len())
            {
                return Err(McpFailure::OutputLimit);
            }
            if v.get("method").is_some() && v.get("id").is_some() {
                return Ok(Awaited::Request(v));
            }
            if let Some(got) = v.get("id") {
                if got == &json!(id) {
                    return Ok(Awaited::Reply(v));
                }
                self.pending.push(v);
            } else {
                self.notifications.push(v);
            }
        }
    }

    /// Closes the child's stdin: the writer thread ends and drops the pipe.
    pub fn close_stdin(&mut self) {
        let (tx, _) = channel();
        self.writer = tx;
    }

    /// Waits at most `budget` for the child to exit: its exit code (`None` when killed by a
    /// signal) and the stderr captured so far. Past `budget` it is a Critical failure.
    pub fn wait_exit(&mut self, budget: Duration) -> (Option<i32>, String) {
        let end = Instant::now() + budget;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    // the drain thread ends at the pipe's EOF, which follows the exit; it is
                    // waited on briefly, in case a grandchild still holds the pipe
                    if let Some(h) = self.stderr_drain.take() {
                        let t = Instant::now();
                        while !h.is_finished() && t.elapsed() < Duration::from_secs(1) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    let err = self
                        .stderr
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    return (status.code(), err);
                }
                Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                Ok(None) => self.critical(&format!("the server did not exit within {budget:?}")),
                Err(e) => self.critical(&format!("waiting for the server failed: {e}")),
            }
        }
    }

    /// Closes the child's stdin, waits at most `budget` for it to exit, then for both of its
    /// pipes to reach their end, and returns everything it wrote. A pipe still open after
    /// `budget` (a grandchild holds it) is a Critical failure: its output cannot be checked, as
    /// is a client that does not keep its output.
    pub fn finish(mut self, budget: Duration) -> Transcript {
        let Some(stdout) = self.stdout.clone() else {
            self.critical(
                "this client does not keep its output; start it with a capturing constructor",
            );
        };
        self.close_stdin();
        let end = Instant::now() + budget;
        let code = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                Ok(None) => self.critical(&format!("the server did not exit within {budget:?}")),
                Err(e) => self.critical(&format!("waiting for the server failed: {e}")),
            }
        };
        for h in [self.stdout_drain.take(), self.stderr_drain.take()]
            .into_iter()
            .flatten()
        {
            while !h.is_finished() {
                if Instant::now() >= end {
                    self.critical(&format!("a pipe of the server stayed open past {budget:?}"));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = h.join();
        }
        let take = |m: &Arc<Mutex<String>>| m.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Transcript {
            code,
            stdout: take(&stdout),
            stderr: take(&self.stderr),
        }
    }

    pub fn next_id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn send(&mut self, v: &Value) {
        self.send_raw(&v.to_string());
    }

    pub fn send_raw(&mut self, line: &str) {
        self.send_raw_within(line, DEADLINE);
    }

    /// Write one line to the server, waiting at most `budget` for it to be accepted.
    pub fn send_raw_within(&mut self, line: &str, budget: Duration) {
        if self.writer.send(line.to_string()).is_err() {
            self.critical("the server closed its input");
        }
        match self.written.recv_timeout(budget) {
            Ok(true) => {}
            Ok(false) => self.critical("the server closed its input"),
            Err(_) => self.critical(&format!(
                "the server did not accept a request within {budget:?}"
            )),
        }
    }

    fn critical(&mut self, what: &str) -> ! {
        // before the kill: whether the server had already ended on its own, and what it said
        let state = match self.child.try_wait() {
            Ok(Some(status)) => format!("had exited ({status})"),
            Ok(None) => "was still running".to_string(),
            Err(e) => format!("state unknown: {e}"),
        };
        let _ = self.child.kill();
        let err = self
            .stderr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let at = err.len().saturating_sub(CRITICAL_STDERR_TAIL);
        let at = (at..err.len())
            .find(|i| err.is_char_boundary(*i))
            .unwrap_or(err.len());
        panic!(
            "CRITICAL: {what} (server pid {} {state}; the last of its stderr: {:?})",
            self.child.id(),
            &err[at..]
        );
    }

    /// The server's stdout ended before the reply `what` names. The end of the stream is the
    /// proof that the server is going away, so the report waits (bounded, `EXIT_OBSERVE`) to
    /// observe its termination and names its exit status, rather than guessing from the time
    /// the call took. A caller tells this failure from a missed deadline by its words ("closed
    /// its output", [`SERVER_GONE`]), never by the elapsed time.
    fn closed_output(&mut self, what: &str) -> ! {
        let end = Instant::now() + EXIT_OBSERVE;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.critical(what)
    }

    /// The raw JSON-RPC response with `id`, waiting at most `budget`.
    pub fn recv(&mut self, id: u64, budget: Duration) -> Value {
        if let Some(i) = self.pending.iter().position(|v| v["id"] == json!(id)) {
            return self.pending.remove(i);
        }
        let end = Instant::now() + budget;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let line = match self.lines.recv_timeout(left) {
                Ok(Incoming::Line(l)) => l,
                Ok(Incoming::Closed) | Err(RecvTimeoutError::Disconnected) => self.closed_output(
                    &format!("the server closed its output before the reply to request {id}"),
                ),
                _ => self.critical(&format!("no reply to request {id} within {budget:?}")),
            };
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v["id"] == json!(id) {
                return v;
            }
            if v.get("id").is_some() {
                self.pending.push(v);
            } else {
                self.keep_notification(v);
            }
        }
    }

    /// The next reply line in arrival order, whatever its id, waiting at most `budget`. Replies
    /// already set aside by [`McpClient::recv`] come first, in the order they arrived.
    pub fn recv_next(&mut self, budget: Duration) -> Value {
        if !self.pending.is_empty() {
            return self.pending.remove(0);
        }
        let end = Instant::now() + budget;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let line = match self.lines.recv_timeout(left) {
                Ok(Incoming::Line(l)) => l,
                Ok(Incoming::Closed) | Err(RecvTimeoutError::Disconnected) => {
                    self.closed_output("the server closed its output before the next reply")
                }
                _ => self.critical(&format!("no reply within {budget:?}")),
            };
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v.get("id").is_some() {
                return v;
            }
            self.keep_notification(v);
        }
    }

    /// Keeps a line with a `method` and no `id`: a notification.
    fn keep_notification(&mut self, v: Value) {
        if v.get("method").is_some() {
            self.notifications.push(v);
        }
    }

    /// The notifications received so far, in arrival order (ib10).
    pub fn notifications(&self) -> &[Value] {
        &self.notifications
    }

    /// The server's reply to `initialize` (its `result` and `id`).
    pub fn initialize_result(&self) -> &Value {
        &self.init
    }

    /// Waits at most `budget` for a line, then takes every line already waiting: notifications go
    /// to [`McpClient::notifications`], replies are set aside for `recv`. Returns the lines taken.
    pub fn drain(&mut self, budget: Duration) -> usize {
        let mut taken = 0;
        let mut wait = budget;
        while let Ok(Incoming::Line(line)) = self.lines.recv_timeout(wait) {
            wait = Duration::ZERO;
            taken += 1;
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v.get("id").is_some() {
                self.pending.push(v);
            } else {
                self.keep_notification(v);
            }
        }
        taken
    }

    /// The `resources` of `resources/list`.
    pub fn list_resources(&mut self) -> Vec<Value> {
        let v = self.request("resources/list", json!({}));
        v["result"]["resources"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// The `resourceTemplates` of `resources/templates/list`.
    pub fn list_resource_templates(&mut self) -> Vec<Value> {
        let v = self.request("resources/templates/list", json!({}));
        v["result"]["resourceTemplates"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// The raw JSON-RPC reply to `resources/read`: `result.contents` or `error`.
    pub fn read_resource(&mut self, uri: &str) -> Value {
        self.request("resources/read", json!({"uri": uri}))
    }

    /// The raw JSON-RPC reply to (legacy) `resources/subscribe`.
    pub fn subscribe(&mut self, uri: &str) -> Value {
        self.request("resources/subscribe", json!({"uri": uri}))
    }

    /// True once a `notifications/resources/updated` for `uri` has arrived, polling for at most
    /// `budget`. It also finds one that arrived earlier.
    pub fn wait_notification(&mut self, uri: &str, budget: Duration) -> bool {
        let end = Instant::now() + budget;
        loop {
            if self.notifications.iter().any(|n| {
                n["method"] == "notifications/resources/updated" && n["params"]["uri"] == uri
            }) {
                return true;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            self.drain(left.min(Duration::from_millis(50)));
        }
    }

    /// Sends one request and returns its raw JSON-RPC reply.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id();
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.recv(id, DEADLINE)
    }

    pub fn call(&mut self, tool: &str, args: Value) -> Reply {
        self.call_within(tool, args, DEADLINE)
    }

    pub fn call_within(&mut self, tool: &str, args: Value, budget: Duration) -> Reply {
        let args = self.prepare(tool, args, None);
        let id = self.next_id();
        let t = Instant::now();
        self.calls += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": args}}));
        let v = self.recv(id, budget);
        self.latencies.push((tool.to_string(), t.elapsed()));
        let reply = decode_reply(&v, false).unwrap_or(Reply::Ok(Value::Null));
        self.observe(tool, &args, None, &reply);
        reply
    }

    pub fn server_pid(&self) -> u32 {
        self.pid
    }

    pub fn tools(&mut self) -> Vec<Value> {
        let id = self.next_id();
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/list", "params": {}}));
        self.recv(id, DEADLINE)["result"]["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// The complete `tools/list` result object, outside the JSON-RPC envelope.
    pub fn tools_result(&mut self) -> Value {
        let id = self.next_id();
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/list", "params": {}}));
        self.recv(id, DEADLINE)["result"].clone()
    }

    /// D-6XAC2: one tool's full help: its whole description and input schema from the untrimmed
    /// registry, as `{tool, description, inputSchema}`. The listing ([`McpClient::tools`]) shows
    /// a short caption and a compact schema instead. It is read with `rdy mcp --describe`, the
    /// same JSON `rdy_schema {tool}` returns (r6202 pins the two equal), so it needs no session
    /// and claims nothing on this connection.
    pub fn tool_help(&mut self, name: &str) -> Value {
        tool_help(name)
    }

    /// Every listed tool with its full help, in the listing's order and shape:
    /// `{name, description, inputSchema}`.
    pub fn full_tools(&mut self) -> Vec<Value> {
        self.tools()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .map(|name| {
                let h = tool_help(name);
                json!({"name": h["tool"], "description": h["description"], "inputSchema": h["inputSchema"]})
            })
            .collect()
    }

    /// The server still answers a normal read within the deadline.
    pub fn alive(&mut self) {
        match self.call("rdy_overview", json!({})) {
            Reply::Ok(_) | Reply::ToolError(_) => {}
            Reply::RpcError(e) => {
                self.critical(&format!("rdy_overview failed at the protocol level: {e}"))
            }
        }
    }

    pub fn calls(&self) -> usize {
        self.calls
    }

    pub fn latencies(&self) -> &[(String, Duration)] {
        &self.latencies
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake server: answers `initialize`, then sends one notification and one reply with an id
    /// the client is not waiting for.
    fn fake() -> McpClient {
        let script = steps(&[
            "read",
            r#"say {"jsonrpc":"2.0","id":1,"result":{"capabilities":{"resources":{"subscribe":true}}}}"#,
            r#"say {"jsonrpc":"2.0","method":"notifications/resources/updated","params":{"uri":"rdy://inbox"}}"#,
            r#"say {"jsonrpc":"2.0","id":99,"result":{}}"#,
            "hang",
        ]);
        let mut cmd = peer(&script, &[]);
        cmd.stderr(Stdio::null());
        McpClient::launch(cmd)
    }

    #[test]
    fn ib10_the_client_keeps_the_initialize_reply_and_the_notifications() {
        let mut c = fake();
        assert_eq!(
            c.initialize_result()["result"]["capabilities"]["resources"]["subscribe"],
            true
        );
        assert!(c.wait_notification("rdy://inbox", Duration::from_secs(10)));
        // the one notification the fake sent, and nothing taken for one
        let uris: Vec<&str> = c
            .notifications()
            .iter()
            .map(|n| n["params"]["uri"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(uris, ["rdy://inbox"]);
        // the reply that was not asked for is set aside, never taken for a notification
        assert_eq!(c.recv(99, Duration::from_secs(5))["id"], 99);
    }

    /// The bounded session's cap in these tests: the release checker's.
    const CAP: usize = platform::RELEASE_CHILD_OUTPUT_MAX;
    /// A peer's reply to `initialize`.
    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"peer","version":"0"}}}"#;

    /// A started client of a stub peer that ends its output with `exit_code` once it has been
    /// initialized (an unbounded client, as the swarm's proxies are).
    fn ends_after_init(exit_code: i32) -> McpClient {
        let script = format!("read\nsay {INIT}\nread\nexit {exit_code}");
        let mut cmd = platform::script_command(&script, None);
        cmd.stderr(Stdio::null());
        McpClient::launch(cmd)
    }

    /// The text of the panic `f` ends in.
    fn failure_of(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
        let p = std::panic::catch_unwind(f).expect_err("the call must fail");
        p.downcast_ref::<String>()
            .cloned()
            .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_default()
    }

    /// The end of the server's output is named as that, with the termination observed, whatever
    /// the budget: it is never reported as a reply that did not come in time.
    #[test]
    fn nb10_the_end_of_the_servers_output_is_not_a_missed_deadline() {
        let mut c = ends_after_init(3);
        let text = failure_of(std::panic::AssertUnwindSafe(|| {
            c.recv(7, Duration::from_secs(120));
        }));
        assert!(
            text.contains("the server closed its output before the reply to request 7"),
            "{text}"
        );
        // the exit is observed before the report, not raced with: the status is named, in the
        // words the platform's `ExitStatus` uses for it
        let status = if cfg!(windows) {
            "had exited (exit code: 3)"
        } else {
            "had exited (exit status: 3)"
        };
        assert!(text.contains(status), "{text}");
        assert!(!text.contains("no reply to request"), "{text}");
        assert!(SERVER_GONE.iter().any(|w| text.contains(w)));
    }

    /// A server that is still there and says nothing is a missed deadline, which no caller may
    /// take for the end of the stream.
    #[test]
    fn nb10_a_silent_live_server_is_a_missed_deadline() {
        let mut c = fake();
        let _ = c.recv(99, Duration::from_secs(5));
        let text = failure_of(std::panic::AssertUnwindSafe(|| {
            c.recv(7, Duration::from_millis(300));
        }));
        assert!(text.contains("no reply to request 7 within"), "{text}");
        assert!(text.contains("was still running"), "{text}");
        assert!(!SERVER_GONE.iter().any(|w| text.contains(w)), "{text}");
    }

    /// A peer script that answers `initialize`, reads the `initialized` notification, then runs
    /// `then`.
    fn after_init(then: &str) -> String {
        format!("read\nsay {INIT}\nread\n{then}")
    }

    /// The steps of a stub peer script, one per line.
    fn steps(lines: &[&str]) -> String {
        lines.join("\n")
    }

    /// `text` as the hex pairs the stub's `rawout` and `rawerr` steps take.
    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Waits until `done` is true. The wait only guards against a hang; no speed is asserted.
    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(120);
        while !done() {
            assert!(Instant::now() < end, "never: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The text a stub step wrote to `file`, once its last line is complete.
    fn written(file: &Path) -> String {
        let mut text = String::new();
        wait_for("the stub wrote its line", || {
            text = std::fs::read_to_string(file).unwrap_or_default();
            text.ends_with('\n')
        });
        text.trim_end().to_string()
    }

    /// A started bounded session of the peer `script`.
    fn bounded(script: &str) -> McpClient {
        McpClient::try_launch_bounded(peer(script, &[]), CAP)
            .unwrap_or_else(|f| panic!("launch: {f:?}: {script}"))
    }

    #[test]
    fn pre3_bounded_mcp_finish_checks_the_rest_of_the_output() {
        use McpFailure::*;
        // Everything the server writes after the last reply, up to the end of its stdout, is
        // checked before a finish succeeds. The peer waits for its input to close first.
        // what, the peer's end, and the finish's exit code or failure
        type Case = (&'static str, String, Result<Option<i32>, McpFailure>);
        let cases: [Case; 14] = [
            (
                "a line that is not JSON",
                "drain\nsay not json".into(),
                Err(Protocol),
            ),
            (
                "a line that is not UTF-8",
                "drain\nrawout ff0a".into(),
                Err(Protocol),
            ),
            (
                "a last line with no LF",
                r#"drain
put {"jsonrpc":"2.0","method":"notifications/message"}"#
                    .into(),
                Err(Protocol),
            ),
            (
                "a JSON line that is not JSON-RPC",
                r#"drain
say {"id":9,"result":{}}"#
                    .into(),
                Err(Protocol),
            ),
            (
                "a response with neither a result nor an error",
                r#"drain
say {"jsonrpc":"2.0","id":9}"#
                    .into(),
                Err(Protocol),
            ),
            (
                "a trailing error that is a string",
                r#"drain
say {"jsonrpc":"2.0","id":9,"error":"bad"}"#
                    .into(),
                Err(Protocol),
            ),
            (
                "a trailing error with no message",
                r#"drain
say {"jsonrpc":"2.0","id":9,"error":{"code":1}}"#
                    .into(),
                Err(Protocol),
            ),
            (
                "a trailing result that is a number",
                r#"drain
say {"jsonrpc":"2.0","id":9,"result":5}"#
                    .into(),
                Err(Protocol),
            ),
            (
                "a trailing result that is null",
                r#"drain
say {"jsonrpc":"2.0","id":9,"result":null}"#
                    .into(),
                Err(Protocol),
            ),
            (
                "a well-formed trailing error that answers no request",
                r#"drain
say {"jsonrpc":"2.0","id":9,"error":{"code":1,"message":"m"}}"#
                    .into(),
                Err(Protocol),
            ),
            (
                "a well-formed trailing result that answers no request",
                r#"drain
say {"jsonrpc":"2.0","id":1,"result":{}}"#
                    .into(),
                Err(Protocol),
            ),
            (
                "a notification",
                r#"drain
say {"jsonrpc":"2.0","method":"notifications/message","params":{}}"#
                    .into(),
                Ok(Some(0)),
            ),
            ("nothing more", "drain".into(), Ok(Some(0))),
            (
                "a nonzero exit, for the caller to judge",
                "drain\nexit 17".into(),
                Ok(Some(17)),
            ),
        ];
        for (what, then, want) in cases {
            let c = bounded(&after_init(&then));
            let pid = c.pid;
            assert_eq!(c.try_finish(DEADLINE).map(|t| t.code), want, "{what}");
            assert!(platform::process_exited(pid), "{what}: the server reaped");
        }
        // Output past the cap still wins over a malformed line, and over an unmatched response.
        for bad in [
            "say not json",
            r#"say {"jsonrpc":"2.0","id":9,"error":"bad"}"#,
        ] {
            let c = bounded(&after_init(&format!("drain\n{bad}\nfill err {CAP} 00")));
            assert_eq!(
                c.try_finish(DEADLINE).map(|_| ()),
                Err(OutputLimit),
                "{bad}"
            );
        }
        // A response set aside during a call (its id answers no request) fails the finish,
        // malformed or well formed; the call itself got its own reply.
        for stray in [
            r#"{"jsonrpc":"2.0","id":9,"error":"bad"}"#,
            r#"{"jsonrpc":"2.0","id":9,"result":5}"#,
            r#"{"jsonrpc":"2.0","id":9,"result":{"content":[{"type":"text","text":"{}"}]}}"#,
        ] {
            let mut c = bounded(&after_init(&format!(
                r#"read
say {stray}
say {{"jsonrpc":"2.0","id":2,"result":{{"content":[{{"type":"text","text":"{{}}"}}]}}}}
drain"#
            )));
            assert!(
                matches!(c.try_call("rdy_overview", json!({})), Ok(Reply::Ok(_))),
                "{stray}: the call's own reply"
            );
            let pid = c.pid;
            assert_eq!(c.try_finish(DEADLINE).map(|_| ()), Err(Protocol), "{stray}");
            assert!(platform::process_exited(pid), "{stray}: the server reaped");
        }
    }

    #[test]
    fn pre3_bounded_mcp_checks_reply_shapes() {
        use McpFailure::*;
        // One tools/call reply line (id 2) from a peer; the session stops after a failure.
        let call = |reply: &str| -> Result<Reply, McpFailure> {
            let mut c = bounded(&after_init(&format!("read\nsay {reply}\ndrain")));
            let got = c.try_call("rdy_overview", json!({}));
            if got.is_err() {
                assert_stopped(&c, reply);
            }
            got
        };
        let result = |r: &str| format!(r#"{{"jsonrpc":"2.0","id":2,"result":{r}}}"#);
        let content = |items: &str| result(&format!(r#"{{"content":[{items}]}}"#));
        let text = r#"{"type":"text","text":"{\"ok\":true}"}"#;
        let refused: Vec<(&str, String)> = vec![
            (
                "an image in place of the text, with a text string",
                content(r#"{"type":"image","text":"{}"}"#),
            ),
            (
                "an image in place of the text, with a text object",
                content(r#"{"type":"image","text":{}}"#),
            ),
            (
                "a text that is not a string",
                content(r#"{"type":"text","text":{}}"#),
            ),
            ("a text with no type", content(r#"{"text":"{}"}"#)),
            ("a content item that is not an object", content(r#""x""#)),
            (
                "an unknown content type",
                content(r#"{"type":"video","text":"{}"}"#),
            ),
            (
                "an image without its data",
                content(&format!(
                    r#"{text},{{"type":"image","mimeType":"image/png"}}"#
                )),
            ),
            (
                "an audio without its mime type",
                content(&format!(r#"{text},{{"type":"audio","data":"AA=="}}"#)),
            ),
            (
                "a resource link without its uri",
                content(&format!(r#"{text},{{"type":"resource_link","name":"n"}}"#)),
            ),
            (
                "an embedded resource with neither text nor blob",
                content(&format!(
                    r#"{text},{{"type":"resource","resource":{{"uri":"rdy://x"}}}}"#
                )),
            ),
            ("no content", result(r#"{"content":[]}"#)),
            ("content that is not an array", result(r#"{"content":"x"}"#)),
            ("a result with no content", result("{}")),
            (
                "isError that is not a boolean",
                result(&format!(r#"{{"content":[{text}],"isError":"yes"}}"#)),
            ),
            (
                "structuredContent that is not an object",
                result(&format!(r#"{{"content":[{text}],"structuredContent":5}}"#)),
            ),
            ("a result that is not an object", result("[1]")),
            (
                "a result and an error together",
                format!(
                    r#"{{"jsonrpc":"2.0","id":2,"result":{{"content":[{text}]}},"error":{{"code":1,"message":"m"}}}}"#
                ),
            ),
            (
                "an error without a message",
                r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602}}"#.into(),
            ),
            (
                "an error code that is not an integer",
                r#"{"jsonrpc":"2.0","id":2,"error":{"code":"x","message":"m"}}"#.into(),
            ),
            (
                "an error that is not an object",
                r#"{"jsonrpc":"2.0","id":2,"error":"x"}"#.into(),
            ),
            (
                "neither a result nor an error",
                r#"{"jsonrpc":"2.0","id":2}"#.into(),
            ),
            (
                "another JSON-RPC version",
                format!(r#"{{"jsonrpc":"1.0","id":2,"result":{{"content":[{text}]}}}}"#),
            ),
            (
                "an id that is neither a number nor a string",
                format!(r#"{{"jsonrpc":"2.0","id":{{}},"result":{{"content":[{text}]}}}}"#),
            ),
            (
                "a request from the server",
                r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#.into(),
            ),
            (
                "a notification whose method is not a string",
                r#"{"jsonrpc":"2.0","method":5}"#.into(),
            ),
        ];
        for (what, reply) in refused {
            assert_eq!(call(&reply).map(|_| ()), Err(Protocol), "{what}: {reply}");
        }

        // Well-formed replies: a text result (with the optional blocks), a tool error and a
        // JSON-RPC error.
        let full = content(&format!(
            r#"{text},{{"type":"image","data":"AA==","mimeType":"image/png"}},{{"type":"audio","data":"AA==","mimeType":"audio/wav"}},{{"type":"resource_link","uri":"rdy://x","name":"x"}},{{"type":"resource","resource":{{"uri":"rdy://x","text":"t"}}}},{{"type":"resource","resource":{{"uri":"rdy://y","blob":"AA=="}}}}"#
        ));
        match call(&full) {
            Ok(Reply::Ok(v)) => assert_eq!(v, json!({"ok": true})),
            other => panic!("a full result: {other:?}"),
        }
        match call(&result(&format!(
            r#"{{"content":[{text}],"isError":true,"structuredContent":{{}}}}"#
        ))) {
            Ok(Reply::ToolError(v)) => assert_eq!(v, json!({"ok": true})),
            other => panic!("a tool error: {other:?}"),
        }
        match call(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"bad","data":1}}"#) {
            Ok(Reply::RpcError(v)) => assert_eq!(v["code"], -32602),
            other => panic!("a JSON-RPC error: {other:?}"),
        }

        // The initialize result has its required fields.
        for (what, init) in [
            (
                "no protocol version",
                r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{},"serverInfo":{"name":"p","version":"0"}}}"#,
            ),
            (
                "no capabilities",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","serverInfo":{"name":"p","version":"0"}}}"#,
            ),
            (
                "no server info",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{}}}"#,
            ),
        ] {
            let script = format!("read\nsay {init}\nhang");
            match McpClient::try_launch_inner(peer(&script, &[]), CAP) {
                Ok(_) => panic!("{what}: the session started"),
                Err((got, c)) => {
                    assert_eq!(got, Protocol, "{what}");
                    assert_stopped(&c.expect("a started session"), what);
                }
            }
        }
    }

    #[test]
    fn pre3_bounded_mcp_stderr_must_be_utf8() {
        use McpFailure::*;
        // A character split across two reads of the stderr drain (each reads at most 4096
        // bytes): the first 4096 bytes end inside it.
        for (what, ch) in [
            ("two bytes", "é"),
            ("three bytes", "€"),
            ("four bytes", "𝄞"),
        ] {
            let lead = 4096 - (ch.len() - 1);
            let c = bounded(&after_init(&format!(
                "drain\nfill err {lead} 61\nrawerr {}",
                hex(ch.as_bytes())
            )));
            let t = c
                .try_finish(DEADLINE)
                .unwrap_or_else(|f| panic!("{what}: {f:?}"));
            assert_eq!(t.stderr, format!("{}{ch}", "a".repeat(lead)), "{what}");
        }
        for (what, bytes) in [
            ("a byte that is never UTF-8", "ff"),
            ("a character cut off at the end", "61c3"),
            ("an unpaired continuation byte", "80"),
        ] {
            let c = bounded(&after_init(&format!("drain\nrawerr {bytes}")));
            let pid = c.pid;
            assert_eq!(c.try_finish(DEADLINE).map(|_| ()), Err(Protocol), "{what}");
            assert!(platform::process_exited(pid), "{what}: the server reaped");
        }
        // During a call, too.
        let mut c = bounded(&after_init("read\nrawerr ff\nhang"));
        assert_eq!(
            c.try_call("rdy_overview", json!({})).map(|_| ()),
            Err(Protocol)
        );
        assert_stopped(&c, "invalid stderr during a call");
        drop(c);

        // An unlimited client keeps its lossy stderr.
        let mut cmd = peer(&format!("read\nrawerr ff\nsay {INIT}\nread\ndrain"), &[]);
        cmd.stderr(Stdio::piped());
        let t = McpClient::launch(cmd).finish(DEADLINE);
        assert_eq!(t.stderr, "\u{fffd}");
    }

    /// A peer: the native stub child running `script`, with the first of `args` as the file its
    /// `note`, `record` and `append` steps write to.
    fn peer(script: &str, args: &[&Path]) -> Command {
        platform::script_command(script, args.first().copied())
    }

    /// A session that was stopped: its workers joined and its server reaped.
    fn assert_stopped(c: &McpClient, what: &str) {
        assert!(c.stopped, "{what}: stopped");
        assert!(c.writer_thread.is_none(), "{what}: the writer joined");
        assert!(c.stdout_drain.is_none(), "{what}: the stdout drain joined");
        assert!(c.stderr_drain.is_none(), "{what}: the stderr drain joined");
        assert!(platform::process_exited(c.pid), "{what}: the server reaped");
    }

    #[test]
    fn pre3_bounded_mcp_is_fallible_and_reaps() {
        use McpFailure::*;
        let deep = format!("read\nsay {}\nhang", "[".repeat(200));
        let over_stdout = format!("read\nfill out {} 00\nhang", CAP + 1);
        let over_stderr = format!("fill err {} 00\nhang", CAP + 1);
        let at_launch: Vec<(&str, String, McpFailure)> = vec![
            (
                "malformed JSON",
                "read\nsay not json\nhang".into(),
                Protocol,
            ),
            (
                "a line that is not JSON-RPC 2.0",
                r#"read
say {"id":1,"result":{}}
hang"#
                    .into(),
                Protocol,
            ),
            (
                "a result that is not an object",
                r#"read
say {"jsonrpc":"2.0","id":1,"result":5}
hang"#
                    .into(),
                Protocol,
            ),
            (
                "an error in place of the result",
                r#"read
say {"jsonrpc":"2.0","id":1,"error":{"code":-1}}
hang"#
                    .into(),
                Protocol,
            ),
            (
                "neither a response nor a notification",
                r#"read
say {"jsonrpc":"2.0"}
hang"#
                    .into(),
                Protocol,
            ),
            ("nesting past the parser's limit", deep, Protocol),
            ("invalid UTF-8", "read\nrawout ff0a\nhang".into(), Protocol),
            (
                "unterminated JSON",
                r#"read
put {"jsonrpc":"2.0","id":1"#
                    .into(),
                Protocol,
            ),
            ("closed output", "read\nexit 0".into(), Io),
            ("oversized JSON", over_stdout, OutputLimit),
            ("stderr overflow", over_stderr, OutputLimit),
        ];
        for (what, script, want) in at_launch {
            match McpClient::try_launch_inner(peer(&script, &[]), CAP) {
                Ok(_) => panic!("{what}: the session started"),
                Err((got, c)) => {
                    assert_eq!(got, want, "{what}");
                    assert_stopped(&c.expect("a started session"), what);
                }
            }
        }
        match McpClient::try_launch_inner(Command::new("/nonexistent/rdy-qa-mcp"), CAP) {
            Err((Io, None)) => {}
            Err((got, _)) => panic!("a server that cannot start: {got:?}"),
            Ok(_) => panic!("a server that cannot start started"),
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let ready = dir.path().join("ready");
        // The server closes its input: the call cannot be written. A child that another test
        // forks while this session's pipe is being made holds a copy of the pipe's read end
        // until that child's exec, and the write then succeeds and the call waits. So each try
        // has a short hang guard, and a try passes only with the write's failure (Io).
        let mut waited = Vec::new();
        loop {
            let _ = std::fs::remove_file(&ready);
            let mut c = McpClient::try_launch_bounded(
                peer(&after_init("closein\nnote ready\nhang"), &[&ready]),
                CAP,
            )
            .expect("launch");
            assert_eq!(written(&ready), "ready", "the peer closed its input");
            c.budget = Duration::from_secs(5);
            let got = c.try_call("rdy_overview", json!({})).map(|_| ());
            assert_stopped(&c, "closed input");
            drop(c);
            if got == Err(Io) {
                break;
            }
            waited.push(got);
            assert!(waited.len() < 5, "closed input: {waited:?}");
        }

        // An injected expiry: no reply within the budget. The peer's own child is killed with it.
        let _ = std::fs::remove_file(&ready);
        let mut c = McpClient::try_launch_bounded(
            peer(&after_init("bghang\nrecord\nhang"), &[&ready]),
            CAP,
        )
        .expect("launch");
        let grandchild: u32 = written(&ready).parse().expect("a pid");
        c.budget = Duration::ZERO;
        assert_eq!(
            c.try_call("rdy_overview", json!({})).map(|_| ()),
            Err(Deadline)
        );
        assert_stopped(&c, "expiry");
        wait_for("the peer's child was killed", || {
            platform::process_exited(grandchild)
        });
        drop(c);

        // A tool result of the wrong shape.
        let mut c = McpClient::try_launch_bounded(
            peer(
                &after_init(
                    r#"read
say {"jsonrpc":"2.0","id":2,"result":{"content":"x"}}
hang"#,
                ),
                &[],
            ),
            CAP,
        )
        .expect("launch");
        assert_eq!(
            c.try_call("rdy_overview", json!({})).map(|_| ()),
            Err(Protocol)
        );
        assert_stopped(&c, "a malformed tool result");
        drop(c);

        // A successful session: a notification is kept, the reply decoded, the server reaped.
        let reply = r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"{\"ok\":true}"}]}}"#;
        let note = r#"{"jsonrpc":"2.0","method":"notifications/message","params":{}}"#;
        let mut c = McpClient::try_launch_bounded(
            peer(
                &after_init(&format!("read\nsay {note}\nsay {reply}\ndrain")),
                &[],
            ),
            CAP,
        )
        .expect("launch");
        let pid = c.pid;
        match c.try_call("rdy_overview", json!({})) {
            Ok(Reply::Ok(v)) => assert_eq!(v, json!({"ok": true})),
            other => panic!("the call: {other:?}"),
        }
        assert_eq!(c.notifications().len(), 1);
        assert_eq!(c.initialize_result()["id"], 1);
        let t = c.try_finish(DEADLINE).expect("finish");
        assert_eq!(t.code, Some(0));
        assert_eq!(t.stdout, format!("{INIT}\n{note}\n{reply}\n"));
        assert!(platform::process_exited(pid), "the server reaped");

        // The cap covers stdout and stderr together: exactly the cap passes, one byte more fails.
        let rest = CAP - (INIT.len() + 1);
        for (extra, want) in [(0, Ok(CAP)), (1, Err(OutputLimit))] {
            let c = McpClient::try_launch_bounded(
                peer(
                    &after_init(&format!("fill err {} 00\ndrain", rest + extra)),
                    &[],
                ),
                CAP,
            )
            .expect("launch");
            let pid = c.pid;
            let got = c
                .try_finish(DEADLINE)
                .map(|t| t.stdout.len() + t.stderr.len());
            assert_eq!(got, want, "{extra} byte(s) past the cap");
            assert!(platform::process_exited(pid), "the server reaped");
        }

        // A server that does not exit when its input closes: the finish's own expiry.
        let c = McpClient::try_launch_bounded(peer(&after_init("hang"), &[]), CAP).expect("launch");
        let pid = c.pid;
        assert_eq!(c.try_finish(Duration::ZERO).map(|_| ()), Err(Deadline));
        assert!(
            platform::process_exited(pid),
            "the server killed and reaped"
        );
    }

    #[test]
    fn ib10_drain_returns_at_once_when_nothing_is_waiting() {
        let mut c = fake();
        assert!(c.wait_notification("rdy://inbox", Duration::from_secs(10)));
        // the fake's one stray reply may still be on its way; once it is taken, nothing is left
        c.drain(Duration::from_millis(200));
        assert_eq!(c.drain(Duration::from_millis(50)), 0);
    }
}
