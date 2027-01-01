//! The scripted agents: one thread and one `rdy mcp` proxy process per agent (ledger F1: code,
//! not a model). Each act of the script is one MCP tool call, plus the calls it needs: a
//! briefing before every write to stable content, and the second call of a two-call act.
//!
//! Journal conventions (Task 5 reads them):
//! - Every tool call writes one `Entry`; the session, the subscription and the first inbox read
//!   that start an agent are setup and write none. A briefing that comes before a write is an
//!   entry of act `brief`, and a second write after `E_BRIEF_STALE` is a second entry.
//! - A write names the change it made in `change`, the block it wrote or created in `block`,
//!   and, for an update, the version it was made from in `base`.
//! - Before a `propose` of a live view the agent answers its change plan (`answer_plan`): a
//!   `plan` entry per page read (its `reply` holds the counts and a row `{id, kind, edge, state}`
//!   for each item the page showed) and one `plan_answer` entry, each naming the view in `view`.
//!   The call answers the open neighbor items with a confirm follow-up by one group (M3e, nb10:
//!   D-YXBXH); the entry's `reply.group` holds `{edge, follow_up, items, returned}` and
//!   `reply.answers` lists every answer the call names, each item once.
//! - `propose`, `land`, `accept_advice`, `version_plan`, `pending` and `accept_deferrals` name
//!   the proposal ref `P-x@n` in `block`; an `Ok` `propose` entry's `reply` is
//!   `{alternatives}`, the choice it made (null: none). `alt_create` names the agent's view in
//!   `view` and the other member's view in `block`. An `Ok` `include` entry's `reply` is
//!   `{included: [<change>]}`. A `land` the person skips because the proposal was made before
//!   its view's set names that proposal too. `dismiss` names the tension label in `block`. No
//!   other act puts anything but a block there.
//! - A pick that resolves to nothing is journaled `Skipped` after a read of a seed block. An act
//!   that finds nothing to do is journaled `Skipped` with a `Skip` reason and no call of its own
//!   (ruling task-4.1): `propose`, `repin`, `include`, `exclude` and `write_no_brief` read the
//!   state they need first (`view_show`, `suspects` entries) and decide from it. A refusal of
//!   an actual call is only ever checked against the closed table (`allowed`); a message text
//!   never turns a refusal into a skip.
//! - `Lost` is journaled only between the kill and the restart: the run expects a kill
//!   (`KillGate::with_kill`), has started it (`KillGate::killing`), and the actor still runs on
//!   the first daemon (epoch 0). Any other lost daemon fails the run with the seed.
//! - A contradiction pair is written through the real flow (ruling task-4.2): the first
//!   member's claim is created, proposed and landed by the person, then the second member
//!   creates its claim against canon. The executor adds no act of its own for this. Each
//!   member writes its marked claim in a view of its own, `a<i>-k<k>` (k spelled), and its next
//!   `Propose` proposes that view (fix round 1, ruling task-5.2): the claim lands, or is shown
//!   with its advice, apart from the agent's other work, and no alternative set closes it.
//! - A `ReviewNext` act judges up to `REVIEW_BATCH` free requests, one `review_next` and one
//!   `review_submit` entry each, so the reviewers keep up with the queue in a run.
//! - ap13 (D-ZWP7Q): an `Ok` `propose` entry's `reply` also holds the reply's `policy` and the
//!   `changes` the call named (null: the whole view). On a seeded draw of 1 in 4 of its proposes
//!   (`scratch_only_draw`), an agent proposes only its scratch changes. When the reply's verdict
//!   accepts, the agent lands the version itself with `rdy_land`, after its propose's turns and
//!   in the landing turn: the reads a person's landing makes (`run::before_land`), then a `land`
//!   entry of the agent that names the proposal, the view and the base, whose `reply` is the
//!   `rdy_land` reply, then the reads after it (`run::after_land`). A landing whose reply the
//!   kill cut is found and audited as the person's is (`people::found_in`).
//! - D-JQD5X: a check act's entries carry `Entry::check` (`CheckFacts`): the check, the request,
//!   the case hash, the review, the verdict and the version, each when the reply gave it. A run is
//!   a `check_run` entry and the author's own pass a `check_submit` entry of the author; a request
//!   is a `check_request` entry; a reviewer's claim is a `review_next` entry and its concern a
//!   `check_submit` entry. The forced rule fixture writes in view `a<i>-rule` (`check_run`
//!   entries naming the claim), the forced hold sequence in view `a<i>-ck` (a `create` entry);
//!   both propose with `propose` entries whose reply holds the version's readiness
//!   (`{ready, issues, warnings}`). A check act that finds no subject is `Skipped`.
use super::journal::{CheckFacts, Entry, InboxRead, Journal, Outcome, Skip, allowed};
use super::m3::{self, M3Hooks};
use super::project::{FIXTURE_KEY, FIXTURE_RULE, SeedBlocks, SwarmProject};
use super::run::{self, Watch};
use super::script::{
    ADVICE_VIEW_SUFFIX, AREAS, Act, CHECK_REASON, Config, HoldStep, Pick, RuleStep, SEED_BLOCKS,
};
use crate::mcp::{McpClient, Reply};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Each call's budget: a hang guard, not a speed check (the budget of `conc1_`).
pub const CALL_BUDGET: Duration = Duration::from_secs(30);
/// How long an actor waits for the run to restart the daemon after a kill (a hang guard).
const RESTART_WAIT: Duration = Duration::from_secs(180);
/// How often an actor tries to open a session on a proxy before the run fails.
const OPEN_TRIES: usize = 8;
/// The tension kinds, as `rdy_tensions {kind}` names them: a read of canon takes one, in turn.
pub(crate) const KINDS: [&str; 10] = [
    "edit_collision",
    "fork",
    "premise_shift",
    "area_overlap",
    "duplicate_definition",
    "unjustified_change",
    "deprecated_reference",
    "value_disagreement",
    "restatement_drift",
    "semantic",
];
/// The most review requests one `ReviewNext` act judges (ruling task-5.2: the reviewers keep up
/// with the queue in a run, so a contradiction pair is judged before the run ends).
pub const REVIEW_BATCH: usize = 16;
/// The most requests a `ReviewAll` act judges (a hang guard).
const REVIEW_ALL_MAX: usize = 10_000;

/// The daemon generation, shared by the run and every actor. The run calls `restarted` once the
/// killed daemon is gone and the next client may start a new one.
///
/// It also holds the landing turn: an act that decides from a read of the agent's view (a
/// precondition, ruling task-4.1) holds a read turn from that read to its call, and the person's
/// `rdy approve` holds the write turn, so canon never moves between an agent's read and the call
/// that relies on it.
///
/// And it holds the plan turn: an agent that answers its change plan holds it alone, from the
/// plan read to the answers (`plan_turn`), and every other act of an actor that can change a
/// tension holds a shared turn (`act_turn`), so no item the read listed changes before the
/// answers name it (D-ME2HD: a tension item's id moves with its sides). A landing needs none: an
/// agent answers inside its propose, which holds the read turn. An actor takes the landing turn
/// before the plan turn, never the other way. Every other call races freely.
#[derive(Default)]
pub struct KillGate {
    epoch: Mutex<u32>,
    changed: Condvar,
    expects_kill: bool,
    /// Set by the run just before it kills the daemon (`killing`).
    killing: AtomicBool,
    /// When `killing` and `restarted` were called, for a failure's message.
    times: Mutex<(Option<Instant>, Option<Instant>)>,
    turn: RwLock<()>,
    plan: RwLock<()>,
}

impl KillGate {
    /// A gate for a run that never kills the daemon: no call may be lost.
    pub fn new() -> KillGate {
        KillGate::default()
    }

    /// A gate for a run that kills the daemon once (`Config::kill_at` is set) and then calls
    /// `restarted`. A call is lost, and journaled `Lost`, only between those two.
    pub fn with_kill() -> KillGate {
        KillGate {
            expects_kill: true,
            ..KillGate::default()
        }
    }

    /// Whether the run kills the daemon once.
    pub fn expects_kill(&self) -> bool {
        self.expects_kill
    }

    /// The run is about to kill the daemon: from now until `restarted`, a lost call is the
    /// scripted kill's (final review M5).
    pub fn killing(&self) {
        self.times.lock().unwrap_or_else(PoisonError::into_inner).0 = Some(Instant::now());
        self.killing.store(true, Ordering::SeqCst);
    }

    /// How long ago the run started its kill and restarted the daemon, as words.
    pub fn kill_times(&self) -> String {
        let (kill, restart) = *self.times.lock().unwrap_or_else(PoisonError::into_inner);
        let ago = |t: Option<Instant>| {
            t.map_or("never".to_string(), |t| format!("{:?} ago", t.elapsed()))
        };
        format!("kill started {}, restarted {}", ago(kill), ago(restart))
    }

    /// Whether the run has started its kill (`killing`).
    pub fn is_killing(&self) -> bool {
        self.killing.load(Ordering::SeqCst)
    }

    /// The person's turn to land: no act that decides from a read runs while it is held.
    pub fn landing_turn(&self) -> RwLockWriteGuard<'_, ()> {
        self.turn.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// An agent's turn for an act that decides from a read: no landing runs while it is held.
    pub fn read_turn(&self) -> RwLockReadGuard<'_, ()> {
        self.turn.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// An agent's turn to answer its change plan: no other act that can change a tension runs
    /// while it is held.
    pub fn plan_turn(&self) -> RwLockWriteGuard<'_, ()> {
        self.plan.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// An actor's turn for an act that can change a tension: no plan is answered while it is
    /// held.
    pub fn act_turn(&self) -> RwLockReadGuard<'_, ()> {
        self.plan.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// The daemon was killed and may start again: the generation moves to its next number and
    /// every waiting actor goes on.
    pub fn restarted(&self) {
        self.times.lock().unwrap_or_else(PoisonError::into_inner).1 = Some(Instant::now());
        *self.epoch.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.changed.notify_all();
    }

    /// The daemon generation: 0 until `restarted`, then 1.
    pub fn epoch(&self) -> u32 {
        *self.epoch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until the run has restarted the daemon. Past `RESTART_WAIT` it panics with the
    /// run's `seed`: the run never restarted it.
    pub fn wait_restarted(&self, seed: u64) {
        self.wait_restarted_for(seed, RESTART_WAIT);
    }

    fn wait_restarted_for(&self, seed: u64, limit: Duration) {
        let end = Instant::now() + limit;
        let mut epoch = self.epoch.lock().unwrap_or_else(PoisonError::into_inner);
        while *epoch == 0 {
            let left = end.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "swarm seed {seed}: the daemon was killed and the run never restarted it"
            );
            epoch = self
                .changed
                .wait_timeout(epoch, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// What an agent leaves behind when its script ends.
#[derive(Debug, Clone, Default)]
pub struct AgentReport {
    /// The agent's views: its own and the forks it made.
    pub views: BTreeSet<String>,
    /// The proposal refs `P-x@n` it made, oldest first.
    pub proposals: Vec<String>,
    /// The cursor its last inbox read returned.
    pub last_cursor: String,
    /// The cursor of its last read that acked: where a read starts again when `last_cursor` is
    /// past the end of the log after a kill. `None` when the agent does not know it: no ack yet,
    /// or an ack whose reply the kill cut (`persisted_after`).
    pub persisted: Option<String>,
    /// The range of its last inbox read (`InboxRead::range`).
    pub range: u32,
    /// The directories the M3 publication scenario wrote its outputs to (`m3`), for the oracle.
    pub m3_outputs: Vec<PathBuf>,
    /// The copy of the project's log (its segments) the real compact took in its removal window,
    /// before the removal request (`m3`): it holds the payloads the removal zeroed.
    pub pre_removal: Option<PathBuf>,
}

/// What a call met.
pub(crate) enum Res {
    Ok(Value),
    Refused(String, String),
    Lost,
}

/// Where the project lives, for a thread that cannot borrow the `SwarmProject`.
#[derive(Clone)]
pub(crate) struct Where {
    pub dir: PathBuf,
    pub env: Vec<(String, String)>,
    pub seed: u64,
}

impl Where {
    pub fn of(p: &SwarmProject) -> Where {
        Where {
            dir: p.served.dir.path().to_path_buf(),
            env: p.served.env_pairs(),
            seed: p.run_seed,
        }
    }
}

/// One actor's connection: a proxy process with a session, the journal and the gate. It runs a
/// call, journals it, checks a refusal against the closed table, and reconnects after a kill.
pub(crate) struct Link {
    pub at: Where,
    pub actor: String,
    run: String,
    role: &'static str,
    areas: Option<Vec<String>>,
    pub journal: Journal,
    pub gate: Arc<KillGate>,
    client: McpClient,
    /// The daemon generation the calls run against.
    pub epoch: u32,
    pub step: usize,
    /// Set when the actor reconnected after a kill and has not yet been told.
    recovered: bool,
    /// The whole error object of the last call the daemon refused (its `issues`, `corrected`):
    /// the drain resolves an agent's refused `rdy_land` from it.
    pub last_error: Option<Value>,
    /// How many tool calls the link has sent: an M3 scenario counts its own against its bound.
    pub calls: usize,
}

/// The text of a caught panic.
fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<String>()
        .cloned()
        .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_else(|| "a panic".to_string())
}

impl Link {
    /// Starts a proxy and opens the session on it. A proxy that does not come up, or a session
    /// the daemon does not open, is tried again (the daemon may be starting).
    pub fn connect(
        at: Where,
        actor: &str,
        run: &str,
        role: &'static str,
        areas: Option<Vec<String>>,
        journal: Journal,
        gate: Arc<KillGate>,
    ) -> Link {
        let client = Link::open(&at, actor, run, role, &areas);
        Link {
            epoch: gate.epoch(),
            at,
            actor: actor.to_string(),
            run: run.to_string(),
            role,
            areas,
            journal,
            gate,
            client,
            step: 0,
            recovered: false,
            last_error: None,
            calls: 0,
        }
    }

    fn open(
        at: &Where,
        actor: &str,
        run: &str,
        role: &str,
        areas: &Option<Vec<String>>,
    ) -> McpClient {
        let mut last = String::new();
        for _ in 0..OPEN_TRIES {
            let started = catch_unwind(AssertUnwindSafe(|| {
                McpClient::start_proxy_at(&at.dir, &at.env)
            }));
            let mut client = match started {
                Ok(c) => c,
                Err(p) => {
                    last = panic_text(&*p);
                    std::thread::sleep(Duration::from_millis(300));
                    continue;
                }
            };
            let mut args = json!({"actor": actor, "run": run, "role": role});
            if let Some(a) = areas {
                args["areas"] = json!(a);
            }
            let opened = catch_unwind(AssertUnwindSafe(|| {
                let r = client.call_within("rdy_session", args, CALL_BUDGET);
                if r.is_ok() {
                    // the notification is best effort; the inbox is the reliable path
                    client.subscribe("rdy://inbox");
                }
                r
            }));
            match opened {
                Ok(Reply::Ok(_)) => return client,
                Ok(other) => last = format!("{other:?}"),
                Err(p) => last = panic_text(&*p),
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        panic!(
            "swarm seed {}: {actor} could not open a session: {last}",
            at.seed
        );
    }

    /// The panic of an unexpected result.
    pub fn fail(&self, act: &str, what: &str) -> ! {
        panic!(
            "swarm seed {}: {} step {} ({act}) {what}",
            self.at.seed, self.actor, self.step
        )
    }

    /// One tool call, with nothing journaled.
    pub fn raw(&mut self, act: &str, tool: &str, args: Value) -> Res {
        self.calls += 1;
        let c = &mut self.client;
        let started = Instant::now();
        match catch_unwind(AssertUnwindSafe(|| c.call_within(tool, args, CALL_BUDGET))) {
            Ok(Reply::Ok(v)) => Res::Ok(v),
            Ok(Reply::ToolError(v)) => {
                let res = Res::Refused(
                    v["code"].as_str().unwrap_or("?").to_string(),
                    v["message"].as_str().unwrap_or("").to_string(),
                );
                self.last_error = Some(v);
                res
            }
            Ok(Reply::RpcError(e)) => {
                let gone = e["data"]["code"] == "E_DAEMON_GONE"
                    || e["message"]
                        .as_str()
                        .is_some_and(|m| m.starts_with("E_DAEMON_GONE"));
                if gone {
                    self.lost(act, "E_DAEMON_GONE")
                } else {
                    self.fail(act, &format!("got a protocol error: {e}"))
                }
            }
            Err(p) => {
                let text = panic_text(&*p);
                // a dead proxy: the daemon went away and the proxy with it. It either refuses
                // the write ("closed its input"), or ends its output with the request
                // unanswered ("closed its output"): both are the end of the stream, observed.
                // A reply that merely did not come in time is not, however soon it was given up
                // on: it stays fatal.
                if server_gone(&text) {
                    let took = started.elapsed();
                    self.lost(act, &format!("{text} ({took:?} into call {})", self.calls))
                } else {
                    self.fail(act, &format!("failed: {text}"))
                }
            }
        }
    }

    /// A call the daemon's death cut off. Accepted only in the kill window (`may_lose`); any
    /// other lost daemon is a product crash or an unplanned exit, and fails the run.
    pub fn lost(&self, act: &str, why: &str) -> Res {
        if may_lose(self.gate.expects_kill(), self.gate.is_killing(), self.epoch) {
            Res::Lost
        } else {
            let when = if !self.gate.expects_kill() {
                "in a run that kills nothing".to_string()
            } else if !self.gate.is_killing() {
                "before the run started its kill".to_string()
            } else {
                format!("after the restart (epoch {})", self.epoch)
            };
            // the gate's state too, so a failure names which side of the kill window it hit
            self.fail(
                act,
                &format!(
                    "lost the daemon {when}: {why} [gate: expects kill {}, killing {}, epoch {}, \
                     {}; this actor's epoch {}, recovered {}; proxy pid {}, daemon pid file {}]; \
                     the end of the daemon log: {:?}",
                    self.gate.expects_kill(),
                    self.gate.is_killing(),
                    self.gate.epoch(),
                    self.gate.kill_times(),
                    self.epoch,
                    self.recovered,
                    self.client.server_pid(),
                    daemon_pid_note(&self.at.dir),
                    daemon_log_tail(&self.at.dir),
                ),
            )
        }
    }

    /// Waits for the run to restart the daemon, then opens a new proxy and session.
    pub fn recover(&mut self) {
        self.gate.wait_restarted(self.at.seed);
        self.epoch = self.gate.epoch();
        self.client = Link::open(&self.at, &self.actor, &self.run, self.role, &self.areas);
        self.recovered = true;
    }

    /// Whether the actor reconnected since the last time this was asked.
    pub fn take_recovered(&mut self) -> bool {
        std::mem::take(&mut self.recovered)
    }

    /// A call that writes one journal entry (see `finish`).
    pub fn exec(
        &mut self,
        e: Entry,
        rules: &'static str,
        tool: &str,
        args: Value,
        fill: impl FnOnce(&mut Entry, &Value),
    ) -> Res {
        let res = self.raw(e.act, tool, args);
        self.finish(e, rules, res, fill)
    }

    /// Journals what a call met. `e` holds the act and its fixed fields; the outcome and the
    /// epoch are set here, and `fill` adds what an `Ok` reply names. A refusal is checked against
    /// the closed table for `rules` (the act whose row applies); one outside the table panics
    /// with the seed, whatever its message says. After `Lost` the actor waits for the restart and
    /// reconnects.
    pub fn finish(
        &mut self,
        mut e: Entry,
        rules: &'static str,
        res: Res,
        fill: impl FnOnce(&mut Entry, &Value),
    ) -> Res {
        e.epoch = self.epoch;
        let (outcome, bad) = judge(rules, &res);
        e.outcome = outcome;
        match &res {
            Res::Ok(v) => fill(&mut e, v),
            Res::Refused(_, message) => e.message = Some(message.clone()),
            Res::Lost => {}
        }
        let act = e.act;
        self.journal.record(e);
        if let Some(what) = bad {
            self.fail(act, &what);
        }
        if matches!(res, Res::Lost) {
            self.recover();
        }
        res
    }

    /// The session's run and role, as `connect` opened it: a second connection of the same actor
    /// (an eliciting client, `m3`) opens the same session.
    pub fn session(&self) -> (&str, &'static str) {
        (&self.run, self.role)
    }

    /// The `Entry` of an act at the current step.
    pub fn entry(&self, act: &'static str) -> Entry {
        let mut e = Entry::new(&self.actor, self.step, act, Outcome::Ok);
        e.epoch = self.epoch;
        e
    }
}

/// Whether a call may be lost: the run kills the daemon once, it has started the kill
/// (`KillGate::killing`), and the actor still runs on the daemon that dies (epoch 0). A lost
/// daemon before the kill starts is a product crash (final review M5).
/// The last bytes of the daemon log of the project at `dir`: why a daemon ended, if it said.
fn daemon_log_tail(dir: &std::path::Path) -> String {
    const TAIL: usize = 2048;
    let log = rdy_daemon::RunDir::of_project(dir).log_file();
    let Ok(bytes) = std::fs::read(&log) else {
        return format!("{} unreadable", log.display());
    };
    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(TAIL)..]).into_owned()
}

/// The daemon pid the project's pid file names right now, as words: with the proxy's own pid in
/// the failure, it tells the daemon the run killed from one a later client started.
fn daemon_pid_note(dir: &std::path::Path) -> String {
    let file = rdy_daemon::RunDir::of_project(dir).pid_file();
    match std::fs::read(&file) {
        Ok(bytes) => rdy_daemon::sys::parse_pid_record(&bytes)
            .map_or("unparsable".to_string(), |r| r.pid().to_string()),
        Err(e) => format!("unreadable ({e})"),
    }
}

/// Whether a client's failure text says the server's stream ended (`mcp::SERVER_GONE`).
fn server_gone(text: &str) -> bool {
    crate::mcp::SERVER_GONE.iter().any(|w| text.contains(w))
}

fn may_lose(expects_kill: bool, killing: bool, epoch: u32) -> bool {
    expects_kill && killing && epoch == 0
}

/// The cursor the daemon persisted for the agent after an inbox read, as far as the agent knows:
/// `cursor` after an acknowledged `ack: true` read, else `old`. `None` is unknown (no ack yet,
/// or an ack whose reply the kill cut: the daemon may or may not have persisted it).
fn persisted_after(
    old: Option<String>,
    ack: bool,
    res: &Res,
    cursor: Option<String>,
) -> Option<String> {
    match res {
        Res::Ok(_) if ack => cursor,
        Res::Lost if ack => None,
        _ => old,
    }
}

/// The budget of a whole plan read (`PLAN_MAX_TOKENS`); a cut read goes on with its `next`.
pub(crate) const PLAN_ALL: usize = 100_000;

/// The act and the reason an agent answers an open plan item of `kind` with (D-ME2HD; the acts
/// `allowed_acts` gives each kind, `plan/compute.rs`): `confirm` for a confirm item, `defer` for
/// an update, a rejustify and a re-affirm item, `confirm` for a tension item. `None` for a code
/// item (`update_implementation`): it never gates, so it stays open.
pub(crate) fn plan_answer_for(kind: &str) -> Option<(&'static str, &'static str)> {
    match kind {
        "confirm" => Some(("confirm", "swarm: checked")),
        "update" | "rejustify" | "reaffirm" => Some(("defer", "swarm: later")),
        "tension" => Some(("confirm", "swarm: accepted")),
        _ => None,
    }
}

/// The edge, the follow-up, the act and the reason of the one group an actor answers the neighbor
/// items with (D-YXBXH: "one grouped answer `group: {edge: neighbor}` closes them"): the neighbor
/// items whose follow-up is `confirm`, which M3b's readiness needs an answer for on stable
/// content.
pub const GROUP_EDGE: &str = "neighbor";
pub const GROUP_FOLLOW_UP: &str = "confirm";
pub const GROUP_ACT: &str = "confirm";
pub const GROUP_REASON: &str = "swarm: checked";

/// One item of a plan read, as the answers read it: its id, kind and edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRow {
    pub id: String,
    pub kind: String,
    pub edge: String,
}

/// An item answered by its id: the act and the reason its kind gets (`plan_answer_for`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplicitAnswer {
    pub item: String,
    pub kind: String,
    pub act: &'static str,
    pub reason: &'static str,
}

/// How an actor answers the open items it read: the ids of the group, and the items it answers
/// by id.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlanAnswers {
    /// The open neighbor items with a confirm follow-up, in plan order: one group answers them.
    pub group: Vec<String>,
    /// Every other open item that gates or warns, with the act of its kind.
    pub explicit: Vec<ExplicitAnswer>,
}

/// Whether an item is in the group `{edge: neighbor, follow_up: confirm}` as the engine reads it
/// (`PlanGroup`: follow-up `confirm` names the kinds `confirm` and `rejustify`).
pub fn in_neighbor_group(kind: &str, edge: &str) -> bool {
    edge == GROUP_EDGE && matches!(kind, "confirm" | "rejustify")
}

/// Splits the open items `open` of a plan read: the neighbor confirm items go to the group, each
/// other item keeps the act of its kind (`plan_answer_for`; a neighbor `update` item, which
/// states a literal the write removed, defers like every update item). A code item stays open.
pub fn split_plan_answers(open: &[PlanRow]) -> PlanAnswers {
    let mut out = PlanAnswers::default();
    for row in open {
        if in_neighbor_group(&row.kind, &row.edge) {
            out.group.push(row.id.clone());
        } else if let Some((act, reason)) = plan_answer_for(&row.kind) {
            out.explicit.push(ExplicitAnswer {
                item: row.id.clone(),
                kind: row.kind.clone(),
                act,
                reason,
            });
        }
    }
    out
}

/// What a whole plan read showed: its open items, the neighbor items an earlier answer of the
/// swarm closed, and a compact row for each item for the journal.
#[derive(Debug, Default)]
pub struct PlanRead {
    pub open: Vec<PlanRow>,
    /// Closed neighbor confirm items that carry the group's own answer (`swarm: checked`).
    pub checked: BTreeSet<String>,
}

impl PlanRead {
    /// Takes the items of one page. Returns the page's rows for the journal, as
    /// `{id, kind, edge, state}`.
    pub fn take(&mut self, page: &Value) -> Value {
        let mut rows = vec![];
        for i in page["items"].as_array().into_iter().flatten() {
            let (Some(id), Some(kind)) = (i["id"].as_str(), i["kind"].as_str()) else {
                continue;
            };
            let edge = i["edge"].as_str().unwrap_or_default();
            rows.push(json!({"id": id, "kind": kind, "edge": edge, "state": i["state"]}));
            if i["state"] == "open" {
                self.open.push(PlanRow {
                    id: id.to_string(),
                    kind: kind.to_string(),
                    edge: edge.to_string(),
                });
            } else if is_checked(i) {
                self.checked.insert(id.to_string());
            }
        }
        Value::Array(rows)
    }
}

/// Whether a plan row is a neighbor confirm item that holds the group's answer.
fn is_checked(i: &Value) -> bool {
    i["state"] == "closed"
        && in_neighbor_group(
            i["kind"].as_str().unwrap_or_default(),
            i["edge"].as_str().unwrap_or_default(),
        )
        && i["answer"]["act"] == GROUP_ACT
        && i["answer"]["reason"] == GROUP_REASON
}

/// The pages of an answer reply, whole: `first` and every page its `next` cursor leads to,
/// fetched with `fetch` (a `rdy_plan {page}` call, `rdy plan --page`), in order. `Ok(None)` when
/// `fetch` gave no page (the call was lost to the kill or refused, and the caller has judged it);
/// the error is a cursor that comes round again, which would never end.
pub fn follow_pages(
    first: &Value,
    mut fetch: impl FnMut(&str) -> Option<Value>,
) -> Result<Option<Vec<Value>>, String> {
    let mut pages = vec![first.clone()];
    let mut seen: BTreeSet<String> = BTreeSet::new();
    while let Some(next) = pages[pages.len() - 1]["next"].as_str().map(str::to_string) {
        if !seen.insert(next.clone()) {
            return Err(format!("the answer reply's cursor {next} came round again"));
        }
        match fetch(&next) {
            Some(page) => pages.push(page),
            None => return Ok(None),
        }
    }
    Ok(Some(pages))
}

/// The ids a group answer returned, and the refusal text when they are not exactly the group.
/// `pages` are the whole plan the answers left (`follow_pages` over `rdy_plan`'s reply or `rdy
/// --json plan`'s): the neighbor confirm items that carry the group's answer, less those `before`
/// the call already held. They must be exactly the group: every id once, none missing and none
/// outside it, on any page. The ids come in plan order.
pub fn group_returned(
    pages: &[Value],
    group: &[String],
    before: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    let returned: Vec<String> = pages
        .iter()
        .flat_map(|p| p["items"].as_array().into_iter().flatten())
        .filter(|i| is_checked(i))
        .filter_map(|i| i["id"].as_str())
        .filter(|id| !before.contains(*id))
        .map(str::to_string)
        .collect();
    let shown: BTreeSet<&String> = group.iter().collect();
    let got: BTreeSet<&String> = returned.iter().collect();
    if got != shown || got.len() != returned.len() || shown.len() != group.len() {
        return Err(format!(
            "the group answered {returned:?} over {} page(s), and the plan showed {group:?}",
            pages.len()
        ));
    }
    Ok(returned)
}

/// The group's answer spec of an `rdy_plan` call.
pub fn group_spec() -> Value {
    json!({
        "group": {"edge": GROUP_EDGE, "follow_up": GROUP_FOLLOW_UP},
        "act": GROUP_ACT,
        "reason": GROUP_REASON,
    })
}

/// The journal reply of a `plan_answer` entry (`{answers: [{item, kind, act, reason}], group?}`):
/// every answer the call names, the group's items first, and for a call that carries the group
/// `group: {edge, follow_up, items}` (the displayed items the group answers), to which
/// `returned` is added when the reply came.
pub fn answers_reply(group: &[String], explicit: &[ExplicitAnswer]) -> Value {
    let mut sent: Vec<Value> = group
        .iter()
        .map(|id| json!({"item": id, "kind": "confirm", "act": GROUP_ACT, "reason": GROUP_REASON}))
        .collect();
    sent.extend(
        explicit
            .iter()
            .map(|a| json!({"item": a.item, "kind": a.kind, "act": a.act, "reason": a.reason})),
    );
    let mut reply = json!({ "answers": sent });
    if !group.is_empty() {
        reply["group"] = json!({
            "edge": GROUP_EDGE,
            "follow_up": GROUP_FOLLOW_UP,
            "items": group,
        });
    }
    reply
}

/// Answers each open item of `view`'s change plan that gates or warns (D-ME2HD, D-45RG6), in one
/// `rdy_plan` call. It reads the plan whole first: one `plan` entry per page, naming the view,
/// whose reply holds the counts and a row for each item. Then it partitions the open items
/// (`split_plan_answers`): the neighbor items with a confirm follow-up are answered by one group,
/// `{edge: neighbor, follow_up: confirm}` (D-YXBXH), and every other item by its id with the act
/// of its kind (`plan_answer_for`). The answers are one `plan_answer` entry naming the view,
/// whose reply lists each answer with its item's kind (`{answers: [{item, kind, act, reason}],
/// group?: {edge, follow_up, items, returned}}`). It holds the plan turn throughout
/// (`KillGate::plan_turn`), so the items it read are the items it answers, and it compares the
/// answers the group returned with the items it displayed before it lets go. With nothing to
/// answer it makes no second call, and with no neighbor item it sends no group. A view whose
/// changes conflict with canon has no plan (the read's `E_CONFLICT_UNRESOLVED`, a row of the
/// table), and a call the kill cuts ends it too: the version proposed next is not ready, and the
/// drain answers its plan once it resolves it.
pub(crate) fn answer_plan(link: &mut Link, view: &str) {
    // from the read to the answers, no other act changes a tension (`KillGate::plan_turn`)
    let gate = link.gate.clone();
    let _turn = gate.plan_turn();
    answer_plan_held(link, view);
}

/// `answer_plan` for a caller that already holds the plan turn (the M3 removal window, `m3`).
pub(crate) fn answer_plan_held(link: &mut Link, view: &str) {
    let mut read = PlanRead::default();
    let mut args = json!({"view": view, "max_tokens": PLAN_ALL});
    loop {
        let mut e = link.entry("plan");
        e.view = Some(view.to_string());
        let mut page = None;
        link.exec(e, "plan", "rdy_plan", args, |en, v| {
            // the entry names each row it showed, so a check sees what was displayed
            let rows = read.take(v);
            en.reply = Some(json!({"counts": v["counts"], "items": rows}));
            page = Some(v.clone());
        });
        let Some(page) = page else { return };
        match page["next"].as_str() {
            Some(next) => args = json!({"page": next, "max_tokens": PLAN_ALL}),
            None => break,
        }
    }
    let split = split_plan_answers(&read.open);
    if split.group.is_empty() && split.explicit.is_empty() {
        return;
    }
    let mut specs: Vec<Value> = vec![];
    if !split.group.is_empty() {
        specs.push(group_spec());
    }
    specs.extend(
        split
            .explicit
            .iter()
            .map(|a| json!({"item": a.item, "act": a.act, "reason": a.reason})),
    );
    let mut e = link.entry("plan_answer");
    e.view = Some(view.to_string());
    // the entry names what it sent, refused or not
    e.reply = Some(answers_reply(&split.group, &split.explicit));
    let group = split.group.clone();
    let before = read.checked.clone();
    let args = json!({"view": view, "answers": specs, "max_tokens": PLAN_ALL});
    // the answers and the rest of their reply's pages, under the same plan turn: the group is
    // compared with every page of what the call returned
    let res = link.raw("plan_answer", "rdy_plan", args);
    let mut returned = None;
    let mut cut_by_kill = false;
    if let Res::Ok(first) = &res
        && !group.is_empty()
    {
        let fetched = follow_pages(first, |next| {
            let args = json!({"page": next, "max_tokens": PLAN_ALL});
            match link.raw("plan_answer", "rdy_plan", args) {
                Res::Ok(v) => Some(v),
                Res::Lost => {
                    cut_by_kill = true;
                    None
                }
                Res::Refused(code, message) => {
                    link.fail("plan_answer", &format!("got {code}: {message}"))
                }
            }
        });
        match fetched {
            Err(text) => link.fail("plan_answer", &text),
            Ok(None) => {}
            Ok(Some(pages)) => returned = Some(group_returned(&pages, &group, &before)),
        }
    }
    let mut mismatch = None;
    link.finish(e, "plan_answer", res, |en, _| match returned {
        Some(Ok(ids)) => {
            if let Some(reply) = en.reply.as_mut() {
                reply["group"]["returned"] = json!(ids);
            }
        }
        Some(Err(text)) => mismatch = Some(text),
        None => {}
    });
    if cut_by_kill {
        // the answers were acknowledged and the daemon died under the rest of their reply
        link.recover();
    }
    if let Some(text) = mismatch {
        link.fail("plan_answer", &text);
    }
}

/// The tension labels of a proposal's advised entries (`rdy_read P-x@n`'s `proposal.advised`):
/// open semantic tensions of the event-derived set.
pub(crate) fn advised_labels(proposal: &Value) -> Vec<String> {
    proposal["advised"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["tension"].as_str().map(str::to_string))
        .collect()
}

/// What a call met, as the journal records it, and the failure text when it is a refusal the
/// closed table for `rules` does not allow.
fn judge(rules: &str, res: &Res) -> (Outcome, Option<String>) {
    match res {
        Res::Ok(_) => (Outcome::Ok, None),
        Res::Refused(code, message) => (
            Outcome::Refused(code.clone()),
            (!allowed(rules, code)).then(|| format!("got {code}: {message}")),
        ),
        Res::Lost => (Outcome::Lost, None),
    }
}

/// The tension labels a reply lists as open: a write, view-op or propose reply's new tensions on
/// the actor's changes, or a listing's rows. A read-time intent overlap and the landing form of an
/// open proposal (a row with `proposal`) are left out: neither is a tension of the event-derived
/// set, so neither is ever logged (sg5).
pub(crate) fn labels_of(rows: &Value) -> Vec<String> {
    rows.as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["status"].as_str().is_none_or(|s| s == "open"))
        .filter(|t| t["read_time"] != true && t.get("proposal").is_none())
        .filter_map(|t| t["id"].as_str().map(str::to_string))
        .collect()
}

/// The tension label of an inbox `tension_opened` entry: `tn-` and the first 12 digits of the
/// tension's id (the first of the entry's `ids`).
pub(crate) fn inbox_labels(entries: &[Value]) -> Vec<String> {
    entries
        .iter()
        .filter(|e| e["event"] == "tension_opened")
        .filter_map(|e| e["ids"][0].as_str())
        .map(|id| format!("tn-{}", &id[..id.len().min(12)]))
        .collect()
}

/// Letters for a number (`0` is `a`, `26` is `ba`): the generated texts hold no digits, which
/// the value detectors would read.
pub(crate) fn spell(mut n: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push((b'a' + (n % 26) as u8) as char);
        n /= 26;
        if n == 0 {
            break;
        }
    }
    out.iter().rev().collect()
}

/// A seeded draw of 1 in `one_in`: a pure function of the run's seed, a salt that names the draw,
/// and the draw's index `n` (SplitMix64 of the three). The interleaving never changes it.
pub(crate) fn drawn(seed: u64, salt: u64, n: u64, one_in: u64) -> bool {
    seeded(seed, salt, n).is_multiple_of(one_in.max(1))
}

/// The seeded number behind `drawn`: SplitMix64 of the seed, the salt and the index.
pub(crate) fn seeded(seed: u64, salt: u64, n: u64) -> u64 {
    let mut z = (seed ^ salt).wrapping_add(n.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The salt of the scratch-only draw.
const SCRATCH_ONLY: u64 = 0x7363_7261_7463_6800;

/// ap13: whether agent `i`'s propose number `n` (from 0) of the run with `seed` proposes only its
/// scratch changes: a seeded draw of 1 in 4.
pub fn scratch_only_draw(seed: u64, i: usize, n: usize) -> bool {
    drawn(seed, SCRATCH_ONLY ^ ((i as u64) << 32), n as u64, 4)
}

/// ap13: the justification of every scratch write: an editorial `clarify`.
pub(crate) fn scratch_editorial() -> Value {
    json!({"class": "clarify", "reason": "swarm: scratch note"})
}

/// The text of a claim that agent `name` writes in pass `pass` to cite `target`: each agent's
/// own words, so two citations of one block never share a normative text (a
/// `duplicate_definition`).
fn cite_text(name: &str, pass: usize, target: &str) -> String {
    format!(
        "Agent {name} builds on {{{{{target}}}}} in pass {}.",
        spell(pass)
    )
}

/// The area of every claim an agent created, by block id (a block id is unique in a project, and
/// a process may run several projects). An agent writing another agent's claim needs it for the
/// decision it implements.
fn area_registry() -> &'static Mutex<HashMap<String, usize>> {
    static R: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    R.get_or_init(Mutex::default)
}

pub(crate) fn area_of(block: &str) -> Option<usize> {
    area_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(block)
        .copied()
}

/// What a read of a view found.
enum Shown {
    /// The daemon died under the read; the actor has reconnected and the act ends.
    Lost,
    /// No view of that name exists.
    Missing,
    /// The view: whether it is closed, the changes it includes that have not landed, and the
    /// blocks it holds conflicted.
    View {
        closed: bool,
        changes: Vec<String>,
        conflicts: BTreeSet<String>,
    },
}

/// The index of the first of `ids` that is not in `conflicted`, the blocks a view holds
/// conflicted: the target of a write that names no base (ruling task-5.3). `None` when every one
/// is conflicted.
pub fn first_unconflicted(ids: &[&str], conflicted: &BTreeSet<String>) -> Option<usize> {
    ids.iter().position(|id| !conflicted.contains(*id))
}

/// A block an act aims at, resolved.
struct Target {
    id: String,
    area: usize,
    /// The change of another agent that made the block, when the block came by an include.
    included: Option<String>,
}

/// A claim this agent created.
struct Own {
    id: String,
    area: usize,
    change: String,
}

struct Agent {
    link: Link,
    i: usize,
    view: String,
    seed: SeedBlocks,
    // inbox
    last_cursor: String,
    /// The cursor of the last read that acked, if one did: where a restart without a usable
    /// cursor begins.
    persisted: Option<String>,
    range: u32,
    resume: bool,
    // what this agent holds
    own: Vec<Own>,
    /// The claims this agent made that cite a block, with the block each cites.
    cites: Vec<(String, String)>,
    /// Included changes this agent's claims cite from: a body reference is no dependency, so
    /// excluding one would leave the reference with nothing to point at.
    pinned: BTreeSet<String>,
    included: Vec<String>,
    /// Changes of other agents that landed before this agent included them.
    dead: BTreeSet<String>,
    gone: BTreeSet<String>,
    /// Every change this agent's writes made.
    mine: BTreeSet<String>,
    wrote: bool,
    /// The prose of the scratch doc and the change that made it.
    scratch: Option<(String, String)>,
    /// Every change the agent's scratch writes made, oldest first. An update depends on the
    /// change before it, which wrote the prose it updates, and on no other change; a create
    /// depends on nothing. So those a view holds are closed under dependencies.
    scratch_changes: Vec<String>,
    /// How many `Propose` acts the agent has started: the index of `scratch_only_draw`.
    proposes: usize,
    /// Where the violations of the agent's own landings go (the run's landing checks).
    watch: Option<Watch>,
    alt_set: Option<String>,
    /// The sets this agent recorded a choice decision for in its own view (O17, D-JQD5X).
    alt_decided: BTreeSet<String>,
    /// The views of this agent's marked claims that it has not yet proposed, oldest first.
    contra_views: Vec<String>,
    forks: usize,
    counter: usize,
    report: AgentReport,
}

/// Starts agent `i`: one thread, one proxy, the session `{actor: "agent:a<i>", run: "a<i>"}`
/// with the area of `i % 3`. The thread runs `acts` and returns the report.
pub fn spawn(
    p: &SwarmProject,
    cfg: &Config,
    i: usize,
    acts: Vec<Act>,
    journal: Journal,
    gate: Arc<KillGate>,
) -> JoinHandle<AgentReport> {
    spawn_paced(p, cfg, i, acts, journal, gate, AgentHooks::default())
}

/// A wait before each step of an actor, given the step: it returns when the step may run.
pub(crate) type Pace = Arc<dyn Fn(usize) + Send + Sync>;

/// What a run adds to an agent (sg5): a wait before each step, and where the violations of the
/// agent's own landings go (ap13).
#[derive(Clone, Default)]
pub(crate) struct AgentHooks {
    pub pace: Option<Pace>,
    pub watch: Option<Watch>,
    /// The forced M3 scenarios of the run (`script::m3_scenarios`): the agent runs each one
    /// scheduled for it after the act of its step (`m3::run`).
    pub m3: M3Hooks,
}

/// Starts agent `i` as `spawn` does, with the forced M3 scenarios `m3` (each runs after the act of
/// its step when it names this agent) and no pace: a test runs a scenario this way.
pub fn spawn_m3(
    p: &SwarmProject,
    cfg: &Config,
    i: usize,
    acts: Vec<Act>,
    journal: Journal,
    gate: Arc<KillGate>,
    m3: M3Hooks,
) -> JoinHandle<AgentReport> {
    let hooks = AgentHooks {
        m3,
        ..AgentHooks::default()
    };
    spawn_paced(p, cfg, i, acts, journal, gate, hooks)
}

/// `spawn`, with the run's `hooks`: a wait before each step (a run keeps its agents within a
/// step of each other, sg5, so a reviewer still runs when a writer creates the claim it judges)
/// and the run's landing checks. A scenario starts on the daemon that runs now: an agent that has
/// not reconnected since the kill does so first.
pub(crate) fn spawn_paced(
    p: &SwarmProject,
    cfg: &Config,
    i: usize,
    acts: Vec<Act>,
    journal: Journal,
    gate: Arc<KillGate>,
    hooks: AgentHooks,
) -> JoinHandle<AgentReport> {
    let at = Where::of(p);
    let seed = p.seed.clone();
    let cfg = *cfg;
    std::thread::spawn(move || {
        let name = format!("a{i}");
        let role = if cfg.is_reviewer(i) {
            "reviewer"
        } else {
            "writer"
        };
        let area = AREAS[i % AREAS.len()].to_string();
        let link = Link::connect(
            at,
            &format!("agent:{name}"),
            &name,
            role,
            Some(vec![area]),
            journal,
            gate,
        );
        let mut a = Agent::new(link, i, seed);
        a.watch = hooks.watch;
        a.start_inbox();
        for (step, act) in acts.iter().enumerate() {
            if let Some(pace) = &hooks.pace {
                pace(step);
            }
            a.link.step = step;
            a.act(act);
            a.after_recovery();
            for sc in hooks.m3.at(i, step) {
                // an agent that has made no call since the kill still holds the dead daemon's
                // connection, and the kill's loss would cut the scenario's first call
                if a.link.epoch < a.link.gate.epoch() {
                    a.link.recover();
                    a.after_recovery();
                }
                let watch = a.watch.clone();
                m3::run(
                    &mut a.link,
                    &a.seed,
                    &sc,
                    watch.as_ref(),
                    &hooks.m3,
                    &mut a.report,
                );
                a.after_recovery();
            }
        }
        a.report.last_cursor = a.last_cursor.clone();
        a.report.persisted = a.persisted.clone();
        a.report.range = a.range;
        a.report
    })
}

impl Agent {
    /// An agent in its starting state: view `a<i>`, nothing written, the inbox not yet read.
    fn new(link: Link, i: usize, seed: SeedBlocks) -> Agent {
        let name = format!("a{i}");
        let mut report = AgentReport::default();
        report.views.insert(name.clone());
        Agent {
            link,
            i,
            view: name,
            seed,
            last_cursor: String::new(),
            persisted: None,
            range: 0,
            resume: false,
            own: Vec::new(),
            cites: Vec::new(),
            pinned: BTreeSet::new(),
            included: Vec::new(),
            dead: BTreeSet::new(),
            gone: BTreeSet::new(),
            mine: BTreeSet::new(),
            wrote: false,
            scratch: None,
            scratch_changes: Vec::new(),
            proposes: 0,
            watch: None,
            alt_set: None,
            alt_decided: BTreeSet::new(),
            contra_views: Vec::new(),
            forks: 0,
            counter: 0,
            report,
        }
    }
}

impl Agent {
    /// Reads the inbox once to start it, and keeps the cursor it returns. A daemon that dies
    /// under the read is waited for, and the read is made again.
    fn start_inbox(&mut self) {
        for _ in 0..3 {
            match self.link.raw("start", "rdy_inbox", json!({})) {
                Res::Ok(v) => {
                    self.last_cursor = v["cursor"].as_str().unwrap_or_default().to_string();
                    return;
                }
                Res::Refused(code, message) => {
                    self.link.fail("start", &format!("got {code}: {message}"));
                }
                Res::Lost => {
                    self.link.recover();
                    self.link.take_recovered();
                }
            }
        }
        self.link
            .fail("start", "lost the daemon three times before the first call");
    }

    fn name(&self) -> String {
        spell(self.i)
    }

    /// When the link reconnected since this was last asked: the next inbox read is the resume
    /// read, and the agent reads what its view still holds (`resync`).
    fn after_recovery(&mut self) {
        if self.link.take_recovered() {
            self.resume = true;
            self.resync();
        }
    }

    /// After a kill the agent does not know whether the view op in flight (an undo, an exclude,
    /// an include) took effect. It reads its view and drops what the view no longer holds.
    /// The read is a journaled `view_show` (final review M7): a view the kill left unmade reads
    /// as empty, and any other refusal fails the run through the closed table.
    fn resync(&mut self) {
        if !self.wrote && self.included.is_empty() {
            return;
        }
        let view = self.view.clone();
        let held: BTreeSet<String> = match self.show(&view) {
            Shown::Lost => return,
            Shown::Missing => BTreeSet::new(),
            Shown::View { changes, .. } => changes.into_iter().collect(),
        };
        self.included.retain(|c| held.contains(c));
        self.gone = self
            .own
            .iter()
            .map(|o| o.change.clone())
            .chain(self.mine.iter().cloned())
            .filter(|c| !held.contains(c))
            .collect();
        if let Some((_, change)) = &self.scratch
            && self.gone.contains(change)
        {
            self.scratch = None;
        }
    }

    fn act(&mut self, act: &Act) {
        // an act that decides from a read of the agent's view holds the read turn from the read
        // to its call: a landing between them would make the read stale (fix round 1)
        // an alternative set is made in that turn too: the person never lands while a set is
        // made and not yet journaled
        let reads_first = matches!(
            act,
            Act::Propose
                | Act::AdviceProposal
                | Act::Include { .. }
                | Act::Exclude { .. }
                | Act::WriteNoBrief { .. }
                | Act::WriteStale { .. }
                | Act::Write { stable: false, .. }
                | Act::AltCreate { .. }
                | Act::Tensions
                | Act::CheckRun { .. }
                | Act::CheckRequest { .. }
        );
        let gate = self.link.gate.clone();
        let turn = reads_first.then(|| gate.read_turn());
        // a propose answers the plan in its own turn first, then takes this one for its call; so
        // does a forced check step, which proposes
        let proposes = matches!(
            act,
            Act::Propose
                | Act::AdviceProposal
                | Act::WinnerAgain
                | Act::CheckRun { rule: Some(_) }
                | Act::CheckRequest { hold: Some(_) }
        );
        let act_turn = (!proposes).then(|| gate.act_turn());
        let mut accepted = None;
        match act {
            Act::Brief { target } => self.brief_act(target),
            Act::Write { target, stable } => self.write_act(target, *stable),
            Act::WriteNoBrief { target } => self.write_no_brief(target),
            Act::WriteStale { target } => self.write_stale(target),
            Act::Create { source: true, .. } => self.include_source(),
            Act::Create {
                area,
                contra,
                source: false,
            } => self.create(area, *contra),
            Act::Collide { with: _, target } => self.collide(target),
            Act::Cite { target } => self.cite(target),
            Act::Repin => self.repin(),
            Act::Fork => self.fork(),
            Act::Include {
                from,
                forced: false,
            } => self.include(*from),
            Act::Include { from, forced: true } => self.forced_include(*from),
            Act::Exclude { forced: false } => self.exclude(),
            Act::Exclude { forced: true } => self.forced_exclude(),
            Act::Undo => self.undo(),
            Act::Intent { area } => self.intent(area),
            Act::AltCreate { with } => self.alt_create(*with),
            Act::Propose => accepted = self.propose(),
            Act::ReviewNext => self.review_next(),
            Act::Tensions => self.tensions(),
            Act::Inbox { ack } => self.inbox(*ack),
            Act::Read { target } => self.read_act(target),
            Act::CheckRun { rule: None } => self.check_run(),
            Act::CheckRun { rule: Some(step) } => self.rule_fixture(*step),
            Act::CheckRequest { hold: None } => self.check_request(),
            Act::CheckRequest { hold: Some(step) } => self.hold_step(*step),
            Act::CheckSubmit => self.check_submit(),
            Act::AdviceClaim { first, area } => self.advice_claim(*first, area),
            Act::ReviewAll => self.review_all(),
            Act::AdviceProposal => self.advice_proposal(),
            Act::WinnerAgain => self.winner_again(),
            Act::Compact => self.compact(),
        }
        // a version the policy accepts the agent lands in the landing turn, which waits for
        // every read turn: its own ends first
        drop(act_turn);
        drop(turn);
        if let Some(pref) = accepted {
            self.land_by_policy(&pref);
        }
    }

    /// ap13 (D-ZWP7Q "The agent's landing act"): the agent lands `pref`, a version whose propose
    /// reply's verdict accepts, with `rdy_land`. It holds the landing turn throughout, as the
    /// person's approve does, and makes the person's reads around it (`run::before_land`,
    /// `run::after_land`). A version with advice a person has not accepted it leaves to the
    /// person's queue: only a person accepts advice. A refusal is checked against the table's
    /// `land` row. A landing whose reply the kill cut is found and audited (`people::found_in`).
    fn land_by_policy(&mut self, pref: &str) {
        let gate = self.link.gate.clone();
        let _turn = gate.landing_turn();
        let Some(before) = run::before_land(&mut self.link, pref) else {
            return;
        };
        if before.advised.is_some() {
            return;
        }
        let mut e = self.link.entry("land");
        e.block = Some(pref.to_string());
        e.view = Some(before.view.clone());
        e.base.clone_from(&before.base);
        let res = self
            .link
            .raw("land", "rdy_land", json!({ "proposal": pref }));
        let res = self
            .link
            .finish(e, "land", res, |en, v| en.reply = Some(v.clone()));
        match res {
            Res::Ok(v) => {
                if let Some(w) = &self.watch {
                    run::after_land(&mut self.link, w, before, &v);
                }
            }
            // the link has reconnected: whether it landed is read on the restarted daemon
            Res::Lost => {
                super::people::found_in(&mut self.link, self.watch.as_ref(), pref, before, false);
            }
            Res::Refused(..) => {}
        }
    }

    // ---- picks ----

    /// The claims of `own` that are still in the view.
    fn own_alive(&self) -> impl Iterator<Item = &Own> {
        self.own.iter().filter(|o| !self.gone.contains(&o.change))
    }

    fn resolve(&self, pick: &Pick) -> Option<Target> {
        match pick {
            Pick::Seed(n) => {
                let (id, area) = self.seed.pick(*n);
                Some(Target {
                    id: id.to_string(),
                    area,
                    included: None,
                })
            }
            Pick::Own(n) => self.own_alive().nth(*n).map(|o| Target {
                id: o.id.clone(),
                area: o.area,
                included: None,
            }),
            Pick::Other { agent, nth } => {
                let who = format!("agent:a{agent}");
                self.link
                    .journal
                    .entries()
                    .into_iter()
                    .filter(|e| e.actor == who && matches!(e.act, "create" | "cite"))
                    .filter(|e| e.outcome == Outcome::Ok)
                    .filter(|e| {
                        e.change
                            .as_ref()
                            .is_some_and(|c| self.included.contains(c) && !self.gone.contains(c))
                    })
                    .filter_map(|e| e.block.zip(e.change))
                    .nth(*nth)
                    .and_then(|(id, change)| {
                        area_of(&id).map(|area| Target {
                            id,
                            area,
                            included: Some(change),
                        })
                    })
            }
        }
    }

    /// A pick that resolved to nothing: the agent reads a seed block instead.
    fn skipped(&mut self, act: &'static str) {
        let (id, _) = self.seed.pick(self.link.step);
        let id = id.to_string();
        let mut e = self.link.entry(act);
        e.block = Some(id.clone());
        e.outcome = Outcome::Skipped;
        match self.link.raw(act, "rdy_read", json!({"id": id})) {
            Res::Ok(_) => {}
            Res::Refused(code, message) => {
                self.link.fail(act, &format!("got {code}: {message}"));
            }
            Res::Lost => e.outcome = Outcome::Lost,
        }
        let lost = e.outcome == Outcome::Lost;
        self.link.journal.record(e);
        if lost {
            self.link.recover();
        }
    }

    /// The act found nothing to do. It is journaled `Skipped` with its reason and makes no call:
    /// the caller decided from a read of the state (`show`, `rdy_suspects`).
    fn skip(&mut self, act: &'static str, why: Skip) {
        let mut e = self.view_entry(act);
        e.outcome = Outcome::Skipped;
        e.skip = Some(why);
        self.link.journal.record(e);
    }

    /// `rdy_view {op: "show"}` of `view`, journaled as a `view_show` entry: what the executor
    /// reads before an act whose precondition is a fact about a view.
    fn show(&mut self, view: &str) -> Shown {
        let mut e = self.link.entry("view_show");
        e.view = Some(view.to_string());
        let args = json!({"op": "show", "view": view, "max_tokens": 100_000});
        let res = self.link.raw("view_show", "rdy_view", args);
        // a view nobody has written to does not exist: that is the answer, not a fault
        if matches!(&res, Res::Refused(code, _) if code == "E_NOT_FOUND") {
            e.outcome = Outcome::Refused("E_NOT_FOUND".to_string());
            self.link.journal.record(e);
            return Shown::Missing;
        }
        let mut shown = None;
        let res = self
            .link
            .finish(e, "view_show", res, |_, v| shown = Some(v.clone()));
        let (Res::Ok(_), Some(v)) = (res, shown) else {
            return Shown::Lost;
        };
        if v.get("omitted").is_some() {
            self.link
                .fail("view_show", "got a reply cut for its budget");
        }
        let ids = |key: &str, field: &str| -> Vec<String> {
            v[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c[field].as_str().map(str::to_string))
                .collect()
        };
        Shown::View {
            closed: v["head"]["closed"].as_bool().unwrap_or(false),
            changes: ids("changes", "id"),
            conflicts: ids("conflicts", "block").into_iter().collect(),
        }
    }

    fn view_entry(&self, act: &'static str) -> Entry {
        let mut e = self.link.entry(act);
        e.view = Some(self.view.clone());
        e
    }

    fn decision(&self, area: usize) -> String {
        self.seed.decisions[area].clone()
    }

    // ---- briefing and writing ----

    /// `rdy_brief` on `ids`: the token and the version of each covered block. `None` after a
    /// kill (the act ends).
    fn brief_call(&mut self, ids: &[String]) -> Option<(String, Vec<Value>)> {
        self.brief_in(ids, None)
    }

    /// `brief_call` in view `scope` (the session's view when `None`).
    fn brief_in(&mut self, ids: &[String], scope: Option<&str>) -> Option<(String, Vec<Value>)> {
        let mut e = self.link.entry("brief");
        e.block = ids.first().cloned();
        let mut token = String::new();
        let mut blocks = Vec::new();
        let mut args = json!({"ids": ids});
        if let Some(v) = scope {
            args["scope"] = json!(v);
        }
        let res = self.link.exec(e, "brief", "rdy_brief", args, |en, v| {
            token = v["base"]["token"].as_str().unwrap_or_default().to_string();
            blocks = v["base"]["blocks"].as_array().cloned().unwrap_or_default();
            en.brief = Some(token.clone());
            en.seen = labels_of(&v["inflight"]["tensions"]);
        });
        matches!(res, Res::Ok(_)).then_some((token, blocks))
    }

    /// Briefs `ids`, then writes `ops` citing the token, as `entry.act` (the table row `rules`
    /// applies). On `E_BRIEF_STALE` it briefs again and writes once more. Returns the last
    /// reply. An entry whose view is not the session's (a marked claim's own view, which the
    /// write makes) briefs canon and writes in that view.
    fn briefed_write(
        &mut self,
        entry: Entry,
        rules: &'static str,
        ids: &[String],
        ops: Value,
        area: usize,
        retry: bool,
    ) -> Res {
        // a marked claim's own view does not exist before its write, which makes it from canon:
        // the briefing reads canon
        let scope = entry
            .view
            .clone()
            .filter(|v| *v != self.view)
            .map(|_| "canon".to_string());
        let implements = ("implements", json!([self.decision(area)]));
        self.briefed_write_with(entry, rules, ids, ops, retry, scope.as_deref(), implements)
    }

    /// `briefed_write`, briefing in `scope` (the session's view when `None`) and justifying the
    /// write with `justify` (`implements` and its decisions, or `editorial` and its class).
    #[allow(clippy::too_many_arguments)]
    fn briefed_write_with(
        &mut self,
        mut entry: Entry,
        rules: &'static str,
        ids: &[String],
        ops: Value,
        retry: bool,
        scope: Option<&str>,
        justify: (&str, Value),
    ) -> Res {
        entry.stable = true;
        let mut tries = 0;
        let other = entry.view.clone().filter(|v| *v != self.view);
        loop {
            let Some((token, blocks)) = self.brief_in(ids, scope) else {
                return Res::Lost;
            };
            let mut ops = ops.clone();
            // an update names the version it was made from: the daemon refuses a block that two
            // sides changed unless the write says which version it edited
            if blocks.len() == 1 && ops[0]["op"] == "update" {
                let version = blocks[0]["version"].as_str().map(str::to_string);
                entry.base.clone_from(&version);
                if let Some(v) = version {
                    ops[0]["base"] = json!(v);
                }
            }
            entry.brief = Some(token.clone());
            let mut args = json!({"ops": ops, "brief": token});
            args[justify.0] = justify.1.clone();
            if let Some(v) = &other {
                args["view"] = json!(v);
            }
            let res = self.write_call(entry.clone(), rules, args);
            if retry
                && tries == 0
                && matches!(&res, Res::Refused(code, _) if code == "E_BRIEF_STALE")
            {
                tries += 1;
                continue;
            }
            return res;
        }
    }

    /// One `rdy_write`; an `Ok` reply names the change and the tensions it opened.
    fn write_call(&mut self, e: Entry, rules: &'static str, args: Value) -> Res {
        let res = self.link.exec(e, rules, "rdy_write", args, |en, v| {
            en.change = v["change"].as_str().map(str::to_string);
            en.seen = labels_of(&v["on_change"]["tensions"]);
            if let Some(id) = v["created"].as_object().and_then(|m| m.values().next()) {
                en.block = id.as_str().map(str::to_string);
            }
        });
        if let Res::Ok(v) = &res {
            self.wrote = true;
            if let Some(c) = v["change"].as_str() {
                self.mine.insert(c.to_string());
            }
        }
        res
    }

    fn brief_act(&mut self, target: &Pick) {
        let Some(t) = self.resolve(target) else {
            return self.skipped("brief");
        };
        let section = self.seed.sections[t.area].clone();
        let mut e = self.link.entry("brief");
        e.block = Some(t.id);
        self.link.exec(
            e,
            "brief",
            "rdy_brief",
            json!({"ids": [section]}),
            |en, v| {
                en.brief = v["base"]["token"].as_str().map(str::to_string);
                en.seen = labels_of(&v["inflight"]["tensions"]);
            },
        );
    }

    fn body(&mut self, what: &str) -> String {
        self.counter += 1;
        format!(
            "Agent {} {what} in pass {}.",
            self.name(),
            spell(self.counter)
        )
    }

    fn write_act(&mut self, target: &Pick, stable: bool) {
        if !stable {
            return self.scratch_write();
        }
        let Some(t) = self.resolve(target) else {
            return self.skipped("write");
        };
        let ops = json!([{"op": "update", "id": t.id, "body": self.body("reworks this rule")}]);
        let mut e = self.view_entry("write");
        e.block = Some(t.id.clone());
        self.briefed_write(e, "write", std::slice::from_ref(&t.id), ops, t.area, true);
    }

    /// A write to content that is not stable: the agent's own scratch doc, created at the first
    /// such write and updated after. Both writes are editorial (`scratch_editorial`, ap13), so
    /// the policy's rule `swarm-drafts` can accept a version of them.
    fn scratch_write(&mut self) {
        let mut e = self.view_entry("write");
        e.stable = false;
        let body = self.body("jots a note");
        match self.scratch.clone() {
            None => {
                let name = format!("scratch-{}-{}", self.view, spell(self.counter));
                let ops = json!([
                    {"op": "create", "type": "doc", "id": "$d",
                     "fields": {"name": name, "title": "Scratch", "doc_type": "overview"}},
                    {"op": "create", "type": "prose", "id": "$p", "parent": "$d", "body": body}
                ]);
                let mut made = None;
                let args = json!({"ops": ops, "editorial": scratch_editorial()});
                let res = self.link.exec(e, "write", "rdy_write", args, |en, v| {
                    en.change = v["change"].as_str().map(str::to_string);
                    en.block = v["created"]["$p"].as_str().map(str::to_string);
                    en.seen = labels_of(&v["on_change"]["tensions"]);
                    made = en.block.clone().zip(en.change.clone());
                });
                if matches!(res, Res::Ok(_)) {
                    self.wrote = true;
                    if let Some((_, change)) = &made {
                        self.mine.insert(change.clone());
                        self.scratch_changes.push(change.clone());
                    }
                    self.scratch = made;
                }
            }
            Some((id, _)) => {
                // the update names no base: a scratch block conflicted in the view is refused,
                // so the agent reads its view first (ruling task-5.3)
                let view = self.view.clone();
                let conflicted = match self.show(&view) {
                    Shown::Lost => return,
                    Shown::Missing => BTreeSet::new(),
                    Shown::View { conflicts, .. } => conflicts,
                };
                if first_unconflicted(&[id.as_str()], &conflicted).is_none() {
                    return self.skip("write", Skip::NoUnconflictedTarget);
                }
                e.block = Some(id.clone());
                let ops = json!([{"op": "update", "id": id, "body": body}]);
                let args = json!({"ops": ops, "editorial": scratch_editorial()});
                if let Res::Ok(v) = self.write_call(e, "write", args)
                    && let Some(c) = v["change"].as_str()
                {
                    self.scratch_changes.push(c.to_string());
                }
            }
        }
    }

    fn write_no_brief(&mut self, target: &Pick) {
        let Some(t) = self.resolve(target) else {
            return self.skipped("write_no_brief");
        };
        // the probe needs a live view: a closed view is refused before the briefing is looked
        // at. A view that does not exist yet is live: the write would create it.
        let view = self.view.clone();
        match self.show(&view) {
            Shown::Lost => return,
            Shown::View { closed: true, .. } => {
                return self.skip("write_no_brief", Skip::NoLiveView);
            }
            Shown::Missing | Shown::View { .. } => {}
        }
        let ops = json!([{"op": "update", "id": t.id, "body": self.body("reworks this rule")}]);
        let mut e = self.view_entry("write_no_brief");
        e.block = Some(t.id);
        e.stable = true;
        let args = json!({"ops": ops, "implements": [self.decision(t.area)]});
        if matches!(self.write_call(e, "write_no_brief", args), Res::Ok(_)) {
            self.link.fail(
                "write_no_brief",
                "landed a stable write that cites no briefing",
            );
        }
    }

    fn write_stale(&mut self, target: &Pick) {
        let Some(t) = self.resolve(target) else {
            return self.skipped("write_stale");
        };
        // the second write names no base, which a block conflicted in the view refuses: the
        // agent reads its view and aims at the pick, or else the first seed block, that its view
        // does not hold conflicted (ruling task-5.3)
        let view = self.view.clone();
        let conflicted = match self.show(&view) {
            Shown::Lost => return,
            Shown::Missing => BTreeSet::new(),
            Shown::View { conflicts, .. } => conflicts,
        };
        let mut candidates = vec![t];
        for n in 0..SEED_BLOCKS {
            let (id, area) = self.seed.pick(n);
            candidates.push(Target {
                id: id.to_string(),
                area,
                included: None,
            });
        }
        let ids: Vec<&str> = candidates.iter().map(|c| c.id.as_str()).collect();
        let Some(k) = first_unconflicted(&ids, &conflicted) else {
            return self.skip("write_stale", Skip::NoUnconflictedTarget);
        };
        let t = candidates.swap_remove(k);
        let Some((token, blocks)) = self.brief_call(std::slice::from_ref(&t.id)) else {
            return;
        };
        let base = blocks
            .first()
            .and_then(|b| b["version"].as_str().map(str::to_string));
        let mut e = self.view_entry("write_stale");
        e.block = Some(t.id.clone());
        e.stable = true;
        e.brief = Some(token.clone());
        e.base.clone_from(&base);
        let ops = json!([{"op": "update", "id": t.id, "base": base,
            "body": self.body("reworks this rule")}]);
        let args = json!({"ops": ops, "brief": token, "implements": [self.decision(t.area)]});
        // the first write may meet what any write meets; only the second is held to the table row
        if !matches!(
            self.write_call(e.clone(), "write", args.clone()),
            Res::Ok(_)
        ) {
            return;
        }
        let mut args = args;
        args["ops"] =
            json!([{"op": "update", "id": t.id, "body": self.body("reworks this rule again")}]);
        if matches!(self.write_call(e, "write_stale", args), Res::Ok(_)) {
            self.link.fail(
                "write_stale",
                "landed a second write on a briefing the first write made stale",
            );
        }
    }

    fn create(&mut self, area: &str, contra: Option<usize>) {
        let k = AREAS.iter().position(|a| *a == area).unwrap_or(0);
        let text = match contra {
            Some(c) => {
                let verb = if self.i.is_multiple_of(2) {
                    "requires"
                } else {
                    "forbids"
                };
                format!(
                    "Agent {} {verb} that settlement is at once. CONTRA-{c}",
                    self.name()
                )
            }
            None => self.body("adds a rule"),
        };
        let ops = json!([{"op": "create", "type": "claim", "id": "$n",
            "parent": self.seed.sections[k], "body": text}]);
        let mut e = self.view_entry("create");
        // a marked claim goes in a view of its own, which the agent's next `Propose` proposes
        let own_view = contra.map(|c| format!("{}-k{}", self.view, spell(c)));
        if let Some(v) = &own_view {
            e.view = Some(v.clone());
        }
        let section = self.seed.sections[k].clone();
        let res = self.briefed_write(e, "create", &[section], ops, k, true);
        match (own_view, &res) {
            (None, _) => self.take_created(&res, k, None),
            (Some(_), Res::Refused(..)) => {}
            // a write the kill cut may have made the view: the drain and the next `Propose` look
            (Some(v), _) => {
                if let Res::Ok(r) = &res
                    && let Some(id) = r["created"]["$n"].as_str()
                {
                    area_registry()
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(id.to_string(), k);
                }
                self.report.views.insert(v.clone());
                self.contra_views.push(v);
            }
        }
    }

    /// Notes the claim a create or cite made (`$n` or `$y` in the reply's `created`).
    fn take_created(&mut self, res: &Res, area: usize, cites: Option<&str>) {
        let Res::Ok(v) = res else { return };
        let (Some(id), Some(change)) = (
            v["created"]
                .as_object()
                .and_then(|m| m.values().next())
                .and_then(Value::as_str),
            v["change"].as_str(),
        ) else {
            return;
        };
        area_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_string(), area);
        self.own.push(Own {
            id: id.to_string(),
            area,
            change: change.to_string(),
        });
        if let Some(target) = cites {
            self.cites.push((id.to_string(), target.to_string()));
        }
    }

    fn collide(&mut self, target: &Pick) {
        let Some(t) = self.resolve(target) else {
            return self.skipped("collide");
        };
        let ops =
            json!([{"op": "update", "id": t.id, "body": self.body("fixes this rule its own way")}]);
        let mut e = self.view_entry("collide");
        e.block = Some(t.id.clone());
        self.briefed_write(e, "collide", std::slice::from_ref(&t.id), ops, t.area, true);
    }

    fn cite(&mut self, target: &Pick) {
        let Some(t) = self.resolve(target) else {
            return self.skipped("cite");
        };
        self.counter += 1;
        let body = cite_text(&self.name(), self.counter, &t.id);
        let ops = json!([{"op": "create", "type": "claim", "id": "$y",
            "parent": self.seed.sections[t.area], "body": body}]);
        let e = self.view_entry("cite");
        let section = self.seed.sections[t.area].clone();
        let res = self.briefed_write(e, "cite", &[section], ops, t.area, true);
        self.take_created(&res, t.area, Some(&t.id));
        if let (Res::Ok(_), Some(change)) = (&res, t.included) {
            self.pinned.insert(change);
        }
    }

    fn repin(&mut self) {
        // a repin has something to do for a claim of this agent whose cited block changed since
        // the claim pinned it; `rdy_suspects` names those, with the reason `changed`
        let alive: Vec<String> = self
            .cites
            .iter()
            .filter(|(id, _)| self.own_alive().any(|o| o.id == *id))
            .map(|(id, _)| id.clone())
            .collect();
        if alive.is_empty() {
            return self.skip("repin", Skip::NothingToRepin);
        }
        let mut changed: BTreeSet<String> = BTreeSet::new();
        let e = self.link.entry("suspects");
        let res = self.link.exec(
            e,
            "suspects",
            "rdy_suspects",
            json!({"max_tokens": 100_000}),
            |_, v| {
                changed.extend(
                    v["items"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|s| s["reason"] == "changed")
                        .filter_map(|s| s["block"].as_str().map(str::to_string)),
                );
            },
        );
        let Res::Ok(reply) = res else { return };
        if reply.get("omitted").is_some() {
            self.link.fail("suspects", "got a reply cut for its budget");
        }
        let Some(id) = alive.into_iter().rev().find(|id| changed.contains(id)) else {
            return self.skip("repin", Skip::NothingToRepin);
        };
        let area = area_of(&id).unwrap_or(0);
        let ops = json!([{"op": "repin", "id": id}]);
        let mut e = self.view_entry("repin");
        e.block = Some(id.clone());
        self.briefed_write(e, "repin", &[id], ops, area, true);
    }
}

/// The `as-` set id (12 hex digits) a refusal names, if any.
fn set_in(text: &str) -> Option<String> {
    let at = text.find("as-")?;
    let id: String = text[at..].chars().take(3 + 12).collect();
    (id.len() == 15 && id[3..].chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
}

/// The arguments of `rdy_review_submit` for a leased case (ledger O4). When both blocks of the
/// case hold the same `CONTRA-<k>` marker the verdict is `tension`, with one citation per block.
/// For an even `k` it advises blocking: `severity: "blocking"` and a `reason`. For an odd `k` it
/// advises nothing: no `severity` and no `reason` are sent. Any other case is `no_tension`.
pub(crate) fn verdict_args(request: &Value, case_hash: &Value, blocks: &[Value]) -> Value {
    let markers: Vec<Option<usize>> = blocks
        .iter()
        .map(|b| {
            let text: String = b["text"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ");
            marker(&text)
        })
        .collect();
    let mut args = json!({"request": request, "case_hash": case_hash});
    match markers.as_slice() {
        [Some(a), Some(b)] if a == b => {
            let k = *a;
            args["verdict"] = json!("tension");
            args["citations"] = json!(
                blocks
                    .iter()
                    .map(|b| json!({"block": b["id"],
                        "note": format!("these two cannot both hold: CONTRA-{k}")}))
                    .collect::<Vec<_>>()
            );
            if k % 2 == 0 {
                args["severity"] = json!("blocking");
                args["reason"] = json!(format!("scripted advice CONTRA-{k}"));
            }
        }
        _ => args["verdict"] = json!("no_tension"),
    }
    args
}

/// The `CONTRA-<k>` marker in `text`: `k`.
fn marker(text: &str) -> Option<usize> {
    let at = text.find("CONTRA-")? + "CONTRA-".len();
    let digits: String = text[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// The views that belong to an alternative set some agent created, per the journal. A change
/// written in one stays bound to its set, whatever view includes it, and the including view
/// cannot land.
fn views_in_sets(journal: &Journal) -> BTreeSet<String> {
    journal
        .entries()
        .iter()
        .filter(|e| e.act == "alt_create" && e.outcome == Outcome::Ok)
        .flat_map(|e| e.view.iter().chain(e.block.iter()).cloned())
        .collect()
}

impl Agent {
    fn fork(&mut self) {
        if !self.wrote {
            return self.skipped("fork");
        }
        self.forks += 1;
        let name = format!("{}-f{}", self.view, spell(self.forks));
        let e = self.view_entry("fork");
        let args = json!({"op": "fork", "from": self.view, "name": name});
        if matches!(
            self.link.exec(e, "fork", "rdy_view", args, |_, _| {}),
            Res::Ok(_)
        ) {
            self.report.views.insert(name);
        }
    }

    fn include(&mut self, from: usize) {
        let who = format!("agent:a{from}");
        let theirs = format!("a{from}");
        let entries = self.link.journal.entries();
        let in_a_set = views_in_sets(&self.link.journal);
        let candidates: Vec<String> = entries
            .into_iter()
            .rev()
            .filter(|_| from != self.i && !in_a_set.contains(&theirs))
            .filter(|e| e.actor == who && e.outcome == Outcome::Ok)
            .filter(|e| e.view.as_deref() == Some(theirs.as_str()))
            // only a claim the agent created: it depends on nothing but canon. A claim that cites
            // a block only its author's view holds would leave the including view's proposal
            // with a reference to nothing in canon, and a change that updates a block drags in
            // the changes it depends on, which may be bound to an alternative set
            .filter(|e| e.act == "create")
            .filter_map(|e| e.change)
            .filter(|c| !self.included.contains(c) && !self.dead.contains(c))
            .collect();
        if candidates.is_empty() {
            return self.skip("include", Skip::NothingToInclude);
        }
        // the change must still be in its author's view: one that landed is in canon, and an
        // include of it is refused
        let changes = match self.show(&theirs) {
            Shown::Lost => return,
            Shown::Missing => Vec::new(),
            Shown::View { changes, .. } => changes,
        };
        let live = candidates.iter().find(|c| changes.contains(c)).cloned();
        for c in candidates {
            if !changes.contains(&c) {
                self.dead.insert(c);
            }
        }
        match live {
            Some(change) => self.include_change(change),
            None => self.skip("include", Skip::NothingToInclude),
        }
    }

    /// `rdy_view include` of one change of another agent's view.
    fn include_change(&mut self, change: String) {
        let e = self.view_entry("include");
        let args = json!({"op": "include", "changes": [change]});
        let named = change.clone();
        if let Res::Ok(_) = self.link.exec(e, "include", "rdy_view", args, |en, v| {
            en.seen = labels_of(&v["on_change"]["tensions"]);
            // the change it included, which a coverage check reads (fix round 2)
            en.reply = Some(json!({"included": [named]}));
        }) {
            self.gone.remove(&change);
            if !self.included.contains(&change) {
                self.included.push(change);
            }
        }
    }

    fn exclude(&mut self) {
        let Some(change) = self
            .included
            .iter()
            .rev()
            .find(|c| !self.pinned.contains(*c))
            .cloned()
        else {
            return self.skip("exclude", Skip::NothingToExclude);
        };
        // the change must still be in the agent's view: one that landed has left it
        let view = self.view.clone();
        match self.show(&view) {
            Shown::Lost => return,
            Shown::View { changes, .. } if changes.contains(&change) => {}
            // a closed view is refused by the call, and the table allows that refusal
            Shown::View { closed: true, .. } => {}
            Shown::Missing | Shown::View { .. } => {
                self.included.retain(|c| *c != change);
                return self.skip("exclude", Skip::NothingToExclude);
            }
        }
        let e = self.view_entry("exclude");
        let args = json!({"op": "exclude", "changes": [change]});
        let res = self.link.exec(e, "exclude", "rdy_view", args, |en, v| {
            en.seen = labels_of(&v["on_change"]["tensions"]);
        });
        if matches!(res, Res::Ok(_)) {
            self.included.retain(|c| *c != change);
        }
    }

    fn undo(&mut self) {
        if !self.wrote {
            return self.skipped("undo");
        }
        let e = self.view_entry("undo");
        let res = self
            .link
            .exec(e, "undo", "rdy_view", json!({"op": "undo"}), |en, v| {
                en.seen = labels_of(&v["on_change"]["tensions"]);
            });
        let Res::Ok(v) = res else { return };
        let list = |key: &str| -> Vec<String> {
            v[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c.as_str().map(str::to_string))
                .collect()
        };
        for c in list("excluded") {
            self.included.retain(|x| *x != c);
            self.gone.insert(c);
        }
        for c in list("included") {
            self.gone.remove(&c);
            if !self.mine.contains(&c) && !self.included.contains(&c) {
                self.included.push(c);
            }
        }
        if let Some((_, change)) = &self.scratch
            && self.gone.contains(change)
        {
            self.scratch = None;
        }
    }

    fn intent(&mut self, area: &str) {
        let e = self.view_entry("intent");
        let args = json!({"op": "post", "area": area,
            "angle": format!("settle the {area} rules"), "ttl": "30m"});
        self.link.exec(e, "intent", "rdy_intent", args, |_, _| {});
    }

    fn alt_create(&mut self, with: usize) {
        let who = format!("agent:a{with}");
        let other_wrote = self
            .link
            .journal
            .entries()
            .iter()
            .any(|e| e.actor == who && e.outcome == Outcome::Ok && e.change.is_some());
        if with == self.i || !self.wrote || !other_wrote {
            return self.skipped("alt_create");
        }
        let other = format!("a{with}");
        let mut e = self.view_entry("alt_create");
        e.block = Some(other.clone());
        let args = json!({"op": "create", "title": "which rule wins", "members": [
            {"label": self.view, "view": self.view}, {"label": other, "view": other}]});
        if let Res::Ok(v) = self
            .link
            .exec(e, "alt_create", "rdy_alternatives", args, |_, _| {})
        {
            self.alt_set = v["set"]["id"].as_str().map(str::to_string);
        }
    }

    /// Proposes the oldest view of a marked claim not yet proposed, else the agent's view. A live
    /// view's change plan is answered first (`answer_plan`), so the version binds the answers.
    ///
    /// ap13: on a seeded draw of 1 in 4 of its proposes (`scratch_only_draw`), a propose of the
    /// agent's own view that chooses no member names only the scratch changes the view holds
    /// (`rdy_propose {changes}`): they depend on each other and on no other change. With none, it
    /// proposes the whole view. Returns the version when the reply's verdict accepts it: the
    /// agent then lands it (`land_by_policy`).
    fn propose(&mut self) -> Option<String> {
        let n = self.proposes;
        self.proposes += 1;
        let (contra, view, closed, held) = loop {
            let contra = self.contra_views.first().cloned();
            let view = contra.clone().unwrap_or_else(|| self.view.clone());
            let (held, closed) = match self.show(&view) {
                Shown::Lost => return None,
                Shown::Missing => (Vec::new(), false),
                Shown::View {
                    closed: false,
                    changes,
                    ..
                } => (changes, false),
                // a closed view is refused by the call, and the table allows that refusal
                Shown::View { changes, .. } => (changes, true),
            };
            match (held.is_empty() && !closed, &contra) {
                (false, _) => break (contra, view, closed, held),
                // a marked claim the kill cut never made its view: the agent's own view is next
                (true, Some(_)) => {
                    self.contra_views.remove(0);
                }
                (true, None) => {
                    self.skip("propose", Skip::NothingToPropose);
                    return None;
                }
            }
        };
        if !closed {
            answer_plan(&mut self.link, &view);
        }
        // the propose's own call can change a tension (a key change rdy adds)
        let gate = self.link.gate.clone();
        let _act = gate.act_turn();
        let title = format!("{view} step {}", self.link.step);
        let mut args = json!({"title": title, "summary": title, "view": view});
        if contra.is_none()
            && let Some(set) = self.alt_set.clone()
        {
            self.choice_decision(&set);
            args["alternatives"] = json!({"set": set, "chosen": self.view});
        }
        let scratch: Vec<String> = held
            .iter()
            .filter(|c| self.scratch_changes.contains(c))
            .cloned()
            .collect();
        let only_scratch = contra.is_none()
            && !closed
            && self.alt_set.is_none()
            && !scratch.is_empty()
            && scratch_only_draw(self.link.at.seed, self.i, n);
        if only_scratch {
            args["changes"] = json!(scratch);
        }
        for attempt in 0..2 {
            let mut e = self.view_entry("propose");
            e.view = Some(view.clone());
            let mut made = None;
            let mut accepts = false;
            // the entry names the choice it made (null: none), which the person reads, the
            // changes it named (null: the whole view) and the policy's verdict
            let chose = args["alternatives"].clone();
            let named = args["changes"].clone();
            let res = self
                .link
                .exec(e, "propose", "rdy_propose", args.clone(), |en, v| {
                    en.block = v["ref"].as_str().map(str::to_string);
                    en.seen = labels_of(&v["tensions"]);
                    en.reply = Some(json!({"alternatives": chose, "changes": named,
                        "policy": v["policy"]}));
                    made = en.block.clone();
                    accepts = v["policy"]["verdict"] == "accepts";
                });
            match res {
                Res::Ok(_) => {
                    if let Some(r) = &made
                        && !self.report.proposals.contains(r)
                    {
                        self.report.proposals.push(r.clone());
                    }
                    if contra.is_some() {
                        self.contra_views.remove(0);
                    }
                    return made.filter(|_| accepts);
                }
                // the view is a member of a set: the refusal names it, and the agent chooses
                Res::Refused(code, message)
                    if code == "E_ALT_UNCHOSEN" && attempt == 0 && contra.is_none() =>
                {
                    if let Some(set) = set_in(&message) {
                        self.choice_decision(&set);
                        args["alternatives"] = json!({"set": set, "chosen": self.view});
                        // a choosing version names the whole view (O17, D-JQD5X): a scratch-only
                        // list leaves out the choice decision, and the version is not ready
                        if let Some(a) = args.as_object_mut() {
                            a.remove("changes");
                        }
                        self.alt_set = Some(set);
                        continue;
                    }
                }
                // the set is not open any more: the agent forgets it and, as the refusal's fix
                // says ("only an open set takes a choice: propose without alternatives"),
                // proposes again at once without a choice, so a winner's later work reaches the
                // gate in the run (fix round 2, ruling task-5-round1.2)
                Res::Refused(code, _) if code == "E_ALT_MEMBER" && contra.is_none() => {
                    self.alt_set = None;
                    if attempt == 0
                        && let Some(a) = args.as_object_mut()
                        && a.remove("alternatives").is_some()
                    {
                        continue;
                    }
                }
                _ => {}
            }
            return None;
        }
        None
    }

    /// O17 (D-JQD5X, D-8GR43): a choosing version creates the decision of its considered
    /// options. Before its first choice in set `set`, the agent records one proposed decision in
    /// its own view, under its area's section: a decision that needs no content, so it carries
    /// no exception card. Choice-fixture construction only, journaled as a `create`.
    fn choice_decision(&mut self, set: &str) {
        let view = self.view.clone();
        self.choice_decision_in(set, &view);
    }

    /// `choice_decision`, in view `view`.
    fn choice_decision_in(&mut self, set: &str, view: &str) {
        if !self.alt_decided.insert(set.to_string()) {
            return;
        }
        let k = self.i % AREAS.len();
        let section = self.seed.sections[k].clone();
        let ops = json!([{"op": "create", "type": "decision", "id": "$n", "parent": section,
            "fields": {"statement": format!("Agent {} chooses its member of {set}", self.name()),
                       "status": "proposed", "needs_content": false}}]);
        let mut e = self.view_entry("create");
        e.view = Some(view.to_string());
        let implements = ("implements", json!([self.decision(k)]));
        // another view of the agent's holds a claim already: the briefing reads that view
        let scope = (view != self.view).then_some(view);
        let res = self.briefed_write_with(e, "create", &[section], ops, true, scope, implements);
        if !matches!(res, Res::Ok(_)) {
            self.alt_decided.remove(set);
        }
    }

    /// Judges up to `REVIEW_BATCH` free review requests: each a `rdy_review_next` and a
    /// `rdy_review_submit` on the case it leased. It stops when none is free.
    fn review_next(&mut self) {
        for _ in 0..REVIEW_BATCH {
            if !self.review_one() {
                return;
            }
        }
    }

    /// The forced advice sequence's review: judges free review requests until none is left. The
    /// agents wait at the step barrier, so the writes that make requests stop (`REVIEW_ALL_MAX` is
    /// a hang guard).
    fn review_all(&mut self) {
        for _ in 0..REVIEW_ALL_MAX {
            if !self.review_one() {
                return;
            }
        }
    }

    /// The forced advice sequence's claim: a claim marked as pair 0 is, in the agent's advice view,
    /// under the pair's section. A section offers a reviewer only its nearest blocks, so once
    /// the first claim has landed the claim references it: a reference ranks first among the
    /// pairs a change makes, so the pair is judged however full the section is.
    fn advice_claim(&mut self, first: usize, area: &str) {
        let first_view = format!("a{first}-k{}", spell(0));
        let entries = self.link.journal.entries();
        let in_first = |e: &&Entry| e.view.as_deref() == Some(first_view.as_str());
        let landed = entries.iter().filter(in_first).any(|e| {
            (e.act == "land" && e.outcome == Outcome::Ok)
                || (e.act == run::LAND_FOUND && e.reply.is_some())
        });
        let cited = entries
            .iter()
            .filter(in_first)
            .find(|e| e.act == "create" && e.outcome == Outcome::Ok)
            .and_then(|e| e.block.clone())
            .filter(|_| landed);
        let against = cited.map_or(String::new(), |id| format!(", against {{{{{id}}}}}"));
        let body = format!(
            "Agent {} rules on when settlement is at once{against}. CONTRA-0",
            self.name()
        );
        let k = AREAS.iter().position(|a| *a == area).unwrap_or(0);
        let section = self.seed.sections[k].clone();
        let ops = json!([{"op": "create", "type": "claim", "id": "$n", "parent": section,
            "body": body}]);
        let view = format!("a{}{ADVICE_VIEW_SUFFIX}", self.i);
        let mut e = self.view_entry("create");
        e.view = Some(view.clone());
        // a write in the advice view is not a write in the agent's own view
        let own = (self.wrote, self.mine.clone());
        let res = self.briefed_write(e, "create", &[section], ops, k, true);
        (self.wrote, self.mine) = own;
        if !matches!(res, Res::Refused(..)) {
            self.report.views.insert(view);
        }
    }

    /// The forced advice sequence's proposal. It never lands by the policy: the person accepts
    /// the advice on it first.
    fn advice_proposal(&mut self) {
        let view = format!("a{}{ADVICE_VIEW_SUFFIX}", self.i);
        if !self.report.views.contains(&view) {
            return self.skip("propose", Skip::NothingToPropose);
        }
        self.propose_view(&view);
    }

    /// One review: whether a case was leased and judged.
    fn review_one(&mut self) -> bool {
        let e = self.link.entry("review_next");
        let mut case: Option<Value> = None;
        let res = self.link.exec(
            e,
            "review_next",
            "rdy_review_next",
            json!({"kind": "tension"}),
            |_, v| {
                if v["request"].is_string() {
                    case = Some(v.clone());
                }
            },
        );
        let (Res::Ok(_), Some(leased)) = (res, case) else {
            return false;
        };
        let blocks = leased["case"]["blocks"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let args = verdict_args(&leased["request"], &leased["case_hash"], &blocks);
        let e = self.link.entry("review_submit");
        let res = self
            .link
            .exec(e, "review_submit", "rdy_review_submit", args, |en, v| {
                en.seen = v["tension"]
                    .as_str()
                    .map(str::to_string)
                    .into_iter()
                    .collect();
                en.reply = Some(v.clone());
            });
        !matches!(res, Res::Lost)
    }

    /// `rdy_tensions` on the agent's own in-flight work: the tensions involving the last change
    /// its view holds (`involving`, read from the view first), which keeps the read inside its
    /// budget in the deep tier (ruling task-5.5). With no change in flight (no view, an empty one,
    /// or a closed one) the agent reads canon's tensions of one kind, the kind going round with
    /// the step.
    fn tensions(&mut self) {
        let view = self.view.clone();
        // a closed view's changes are not in flight (a member that lost its set)
        let last = match self.show(&view) {
            Shown::Lost => return,
            Shown::Missing | Shown::View { closed: true, .. } => None,
            Shown::View { changes, .. } => changes.last().cloned(),
        };
        let args = match last {
            Some(c) => json!({"involving": c, "max_tokens": 100_000}),
            None => {
                let kind = KINDS[self.link.step % KINDS.len()];
                json!({"scope": "canon", "kind": kind, "max_tokens": 100_000})
            }
        };
        let e = self.link.entry("tensions");
        let res = self
            .link
            .exec(e, "tensions", "rdy_tensions", args, |en, v| {
                en.seen = labels_of(&v["tensions"]);
            });
        if let Res::Ok(v) = res
            && v.get("omitted").is_some()
        {
            self.link.fail("tensions", "got a reply cut for its budget");
        }
    }

    fn inbox(&mut self, ack: bool) {
        let resume = std::mem::take(&mut self.resume);
        let act = if resume { "inbox_resume" } else { "inbox" };
        let since = self.last_cursor.clone();
        let range = self.range;
        let mut cursor = None;
        let e = self.link.entry(act);
        let args = json!({"since": since, "ack": ack, "max_tokens": 100_000});
        let res = self.link.exec(e, act, "rdy_inbox", args, |en, v| {
            let entries = v["entries"].as_array().cloned().unwrap_or_default();
            let c = v["cursor"].as_str().unwrap_or_default().to_string();
            en.seen = inbox_labels(&entries);
            en.inbox = Some(InboxRead {
                since: since.clone(),
                cursor: c.clone(),
                entries,
                range,
            });
            cursor = Some(c);
        });
        self.persisted = persisted_after(self.persisted.take(), ack, &res, cursor.clone());
        match res {
            Res::Ok(_) => self.last_cursor = cursor.unwrap_or_default(),
            // the kill dropped a batch this agent had read: the cursor is past the end of the
            // log. It reads from the cursor the daemon persisted, and that starts a new range.
            // An unknown persisted cursor is journaled as an empty `since`: the range's start
            // cannot be checked (final review M7)
            Res::Refused(code, _) if resume && code == "E_BAD_INPUT" => {
                self.range += 1;
                let since = self.persisted.clone().unwrap_or_default();
                let range = self.range;
                let mut cursor = None;
                let e = self.link.entry("inbox");
                let res = self.link.exec(e, "inbox", "rdy_inbox", json!({}), |en, v| {
                    let entries = v["entries"].as_array().cloned().unwrap_or_default();
                    let c = v["cursor"].as_str().unwrap_or_default().to_string();
                    en.seen = inbox_labels(&entries);
                    en.inbox = Some(InboxRead {
                        since: since.clone(),
                        cursor: c.clone(),
                        entries,
                        range,
                    });
                    cursor = Some(c);
                });
                if matches!(res, Res::Ok(_))
                    && let Some(c) = cursor
                {
                    self.last_cursor = c;
                }
            }
            _ => {}
        }
    }

    /// `rdy_compact {dry_run: false}` through the real MCP link; the journal keeps the whole
    /// report. The act has no permitted refusal: only the seeded kill may cut the call.
    fn compact(&mut self) {
        let e = self.link.entry("compact");
        self.link.exec(
            e,
            "compact",
            "rdy_compact",
            json!({"dry_run": false}),
            |en, v| en.reply = Some(v.clone()),
        );
    }

    fn read_act(&mut self, target: &Pick) {
        let Some(t) = self.resolve(target) else {
            return self.skipped("read");
        };
        let mut e = self.link.entry("read");
        e.block = Some(t.id.clone());
        self.link
            .exec(e, "read", "rdy_read", json!({"id": t.id}), |_, _| {});
    }
}

/// The view of agent `i`'s rule fixture (`RuleStep`).
pub fn rule_view(i: usize) -> String {
    format!("a{i}-rule")
}

/// The view of agent `i`'s hold sequence (`HoldStep`).
pub fn check_view(i: usize) -> String {
    format!("a{i}-ck")
}

/// The source view of agent `i`'s forced include sequence (`script::include_plan`).
pub fn source_view(i: usize) -> String {
    format!("a{i}-in")
}

/// The include view of agent `i`'s forced include sequence: the view it includes the source
/// claim into, then excludes it from.
pub fn include_view(i: usize) -> String {
    format!("a{i}-ex")
}

/// The view of agent `i`'s forced winner sequence that wins its set (`script::winner_plan`).
pub fn winner_view(i: usize) -> String {
    format!("a{i}-wn")
}

/// The view of agent `i`'s forced winner sequence that loses the set.
pub fn loser_view(i: usize) -> String {
    format!("a{i}-wl")
}

/// The note of every scripted check citation.
const CHECK_NOTE: &str = "a person should read this block";

/// The check facts a `rdy_review` run or request reply gives (`request`, `case_hash`).
fn request_facts(check: &str, v: &Value, version: Option<&str>) -> CheckFacts {
    CheckFacts {
        check: Some(check.to_string()),
        request: v["request"].as_str().map(str::to_string),
        case_hash: v["case_hash"].as_str().map(str::to_string),
        version: version.map(str::to_string),
        ..CheckFacts::default()
    }
}

/// The arguments of the deterministic concern on a leased check case (D-JQD5X): one citation, of
/// the first block the case shows, and the reason `CHECK_REASON`. `None` when the case shows no
/// block.
pub(crate) fn concern_args(leased: &Value) -> Option<Value> {
    let block = leased["case"]["blocks"]
        .as_array()?
        .iter()
        .find_map(|b| b["id"].as_str())?;
    Some(json!({
        "request": leased["request"],
        "case_hash": leased["case_hash"],
        "verdict": "concern",
        "citations": [{"block": block, "note": CHECK_NOTE}],
        "reason": CHECK_REASON,
    }))
}

impl Agent {
    /// The changes view `view` holds; `None` when the daemon died under the read or the view is
    /// closed. A view nobody wrote in holds none.
    fn held_in(&mut self, view: &str) -> Option<Vec<String>> {
        match self.show(view) {
            Shown::Lost | Shown::View { closed: true, .. } => None,
            Shown::Missing => Some(vec![]),
            Shown::View { changes, .. } => Some(changes),
        }
    }

    /// The agent's newest editorial change that its view still holds (a scratch write).
    fn editorial_subject(&self, held: &[String]) -> Option<String> {
        self.scratch_changes
            .iter()
            .rev()
            .find(|c| held.contains(c))
            .cloned()
    }

    /// The agent's newest proposed decision that its view still holds: a choice decision it
    /// created (`choice_decision`, a `create` entry naming a `D-` block).
    fn decision_subject(&self, held: &[String]) -> Option<String> {
        self.link
            .journal
            .entries()
            .into_iter()
            .rev()
            .filter(|e| e.actor == self.link.actor && e.act == "create" && e.outcome == Outcome::Ok)
            .filter(|e| e.change.as_ref().is_some_and(|c| held.contains(c)))
            .find_map(|e| e.block.filter(|b| b.starts_with("D-")))
    }

    /// `CheckRun` with no rule step (D-JQD5X): the author runs `decision_review` on its newest
    /// proposed decision, else `meaning_preservation` on its newest editorial change, and
    /// answers its own request with a `pass` that carries no reason and no citations. The run is
    /// a `check_run` entry, the pass a `check_submit` entry of the author; both name the request.
    fn check_run(&mut self) {
        let view = self.view.clone();
        let Some(held) = self.held_in(&view) else {
            return self.skip("check_run", Skip::NothingToCheck);
        };
        let (check, subject) = match self.decision_subject(&held) {
            Some(d) => ("decision_review", d),
            None => match self.editorial_subject(&held) {
                Some(c) => ("meaning_preservation", c),
                None => return self.skip("check_run", Skip::NothingToCheck),
            },
        };
        let mut e = self.view_entry("check_run");
        e.block = Some(subject.clone());
        let mut facts = None;
        let args = json!({"op": "run", "check": check, "subject": subject});
        let res = self.link.exec(e, "check_run", "rdy_review", args, |en, v| {
            let f = request_facts(check, v, None);
            facts = Some(f.clone());
            en.check = Some(f);
        });
        let (Res::Ok(_), Some(f)) = (res, facts) else {
            return;
        };
        let mut e = self.view_entry("check_submit");
        e.block = Some(subject);
        let args = json!({"request": f.request, "case_hash": f.case_hash, "verdict": "pass"});
        self.link
            .exec(e, "check_submit", "rdy_review_submit", args, |en, v| {
                en.check = Some(CheckFacts {
                    review: v["review"].as_str().map(str::to_string),
                    verdict: v["verdict"].as_str().map(str::to_string),
                    ..f
                });
            });
    }

    /// `CheckRequest` with no hold step: the agent requests an independent `meaning_preservation`
    /// review of its newest editorial change (a `check_request` entry naming the request).
    fn check_request(&mut self) {
        let view = self.view.clone();
        let subject = self
            .held_in(&view)
            .and_then(|held| self.editorial_subject(&held));
        let Some(subject) = subject else {
            return self.skip("check_request", Skip::NothingToCheck);
        };
        let check = "meaning_preservation";
        let mut e = self.view_entry("check_request");
        e.block = Some(subject.clone());
        let args = json!({"op": "request", "check": check, "subject": subject});
        self.link
            .exec(e, "check_request", "rdy_review", args, |en, v| {
                en.check = Some(request_facts(check, v, None));
            });
    }

    /// `CheckSubmit`: the reviewer claims the next free independent request of
    /// `meaning_preservation`, else of `decision_review`, and submits the deterministic concern
    /// (`concern_args`). The claim is a `review_next` entry; the verdict a `check_submit` entry
    /// naming the request, its case hash and the review.
    fn check_submit(&mut self) {
        for check in ["meaning_preservation", "decision_review"] {
            let e = self.link.entry("review_next");
            let mut leased = None;
            let res = self.link.exec(
                e,
                "review_next",
                "rdy_review_next",
                json!({ "kind": check }),
                |_, v| {
                    if v["request"].is_string() {
                        leased = Some(v.clone());
                    }
                },
            );
            if matches!(res, Res::Lost) {
                return;
            }
            let Some(leased) = leased else { continue };
            let Some(args) = concern_args(&leased) else {
                self.link.fail(
                    "check_submit",
                    &format!("got a case with no block: {leased}"),
                );
            };
            let mut e = self.link.entry("check_submit");
            e.block = leased["case"]["blocks"][0]["id"]
                .as_str()
                .map(str::to_string);
            let facts = CheckFacts {
                check: Some(check.to_string()),
                request: leased["request"].as_str().map(str::to_string),
                case_hash: leased["case_hash"].as_str().map(str::to_string),
                ..CheckFacts::default()
            };
            e.check = Some(facts.clone());
            self.link
                .exec(e, "check_submit", "rdy_review_submit", args, |en, v| {
                    en.check = Some(CheckFacts {
                        review: v["review"].as_str().map(str::to_string),
                        verdict: v["verdict"].as_str().map(str::to_string),
                        ..facts
                    });
                });
            return;
        }
        self.skip("check_submit", Skip::NoCheckRequest);
    }

    /// Proposes `view` (`answer_plan` first, as `propose` does), journaled as a `propose` entry
    /// naming the view and the version; its reply holds the readiness the person and the checks
    /// read (`{ready, issues, warnings}`, codes only). Returns the version.
    fn propose_view(&mut self, view: &str) -> Option<String> {
        self.propose_view_with(view, Value::Null)
    }

    /// `propose_view`, choosing by `alternatives` (`{set, chosen}`) unless it is null.
    fn propose_view_with(&mut self, view: &str, alternatives: Value) -> Option<String> {
        answer_plan(&mut self.link, view);
        let gate = self.link.gate.clone();
        let _act = gate.act_turn();
        let title = format!("{view} step {}", self.link.step);
        let mut e = self.view_entry("propose");
        e.view = Some(view.to_string());
        let mut made = None;
        let mut args = json!({"title": title, "summary": title, "view": view});
        if !alternatives.is_null() {
            args["alternatives"] = alternatives.clone();
        }
        self.link
            .exec(e, "propose", "rdy_propose", args, |en, v| {
                en.block = v["ref"].as_str().map(str::to_string);
                en.seen = labels_of(&v["tensions"]);
                let codes = |k: &str| -> Vec<Value> {
                    v[k].as_array()
                        .into_iter()
                        .flatten()
                        .map(|i| json!({"code": i["code"], "block": i["block"], "message": i["message"]}))
                        .collect()
                };
                en.reply = Some(json!({"alternatives": alternatives, "changes": null,
                    "policy": v["policy"], "ready": v["ready"],
                    "issues": codes("issues"), "warnings": codes("warnings")}));
                made = en.block.clone();
            });
        if let Some(r) = &made
            && !self.report.proposals.contains(r)
        {
            self.report.proposals.push(r.clone());
        }
        made
    }

    /// The forced winner sequence (`script::winner_plan`), whole in its one step, in two views of
    /// its own, so no other actor's set binds them: a claim in each, a set of the two, the choice
    /// decision and the proposal of `a<i>-wn` that chooses it, landed by the person through the
    /// relay; then one more claim in `a<i>-wn`, proposed with no choice and landed the same way.
    /// The person may take either version from the queue first: that landing counts. A step that
    /// does not succeed ends the sequence; the run's checks then name the seed.
    fn winner_again(&mut self) {
        let (won, lost) = (winner_view(self.i), loser_view(self.i));
        self.report.views.insert(won.clone());
        self.report.views.insert(lost.clone());
        // neither view exists before its first claim: the briefing reads canon
        if !self.winner_claim(&won, "canon", "first") || !self.winner_claim(&lost, "canon", "other")
        {
            return;
        }
        let gate = self.link.gate.clone();
        let set = {
            let _turn = gate.read_turn();
            let _act = gate.act_turn();
            let mut e = self.link.entry("alt_create");
            e.view = Some(won.clone());
            e.block = Some(lost.clone());
            let args = json!({"op": "create", "title": "which fixture wins", "members": [
                {"label": won, "view": won}, {"label": lost, "view": lost}]});
            match self
                .link
                .exec(e, "alt_create", "rdy_alternatives", args, |_, _| {})
            {
                Res::Ok(v) => v["set"]["id"].as_str().map(str::to_string),
                _ => None,
            }
        };
        let Some(set) = set else { return };
        let chosen = {
            let _turn = gate.read_turn();
            {
                let _act = gate.act_turn();
                // the decision is a write in the winner's view, not in the agent's own
                let own = (self.wrote, self.mine.clone());
                self.choice_decision_in(&set, &won);
                (self.wrote, self.mine) = own;
            }
            if !self.alt_decided.contains(&set) {
                return;
            }
            self.propose_view_with(&won, json!({"set": set, "chosen": won}))
        };
        let Some(chosen) = chosen else { return };
        let at = self.link.at.clone();
        let mut relay = Link::connect(
            at,
            "agent:relay",
            "chat",
            "reviewer",
            None,
            self.link.journal.clone(),
            gate.clone(),
        );
        relay.step = self.link.step;
        if !self.land_relayed(&mut relay, &chosen) || !self.winner_claim(&won, &won, "next") {
            return;
        }
        let next = {
            let _turn = gate.read_turn();
            self.propose_view(&won)
        };
        if let Some(next) = next {
            self.land_relayed(&mut relay, &next);
        }
    }

    /// One claim of the forced winner sequence in `view`, briefed in `scope` (a `create` entry
    /// naming the view and the change). Whether the daemon took it.
    fn winner_claim(&mut self, view: &str, scope: &str, which: &str) -> bool {
        let k = self.i % AREAS.len();
        let section = self.seed.sections[k].clone();
        let ops = json!([{"op": "create", "type": "claim", "id": "$w", "parent": section,
            "body": format!("Agent {} keeps the {which} winner fixture.", self.name())}]);
        let gate = self.link.gate.clone();
        // no landing runs between the briefing and the write
        let _turn = gate.read_turn();
        let _act = gate.act_turn();
        let mut e = self.link.entry("create");
        e.view = Some(view.to_string());
        let implements = ("implements", json!([self.decision(k)]));
        // a write in another view is not a write in the agent's own view
        let own = (self.wrote, self.mine.clone());
        let res =
            self.briefed_write_with(e, "create", &[section], ops, true, Some(scope), implements);
        (self.wrote, self.mine) = own;
        let Res::Ok(v) = res else { return false };
        if let Some(id) = v["created"]["$w"].as_str() {
            area_registry()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(id.to_string(), k);
        }
        true
    }

    /// The person lands `pref` through the relay session `relay`, in the landing turn, as their
    /// queued landings do (`people::approve_relayed`). Whether `pref` is landed now: also when
    /// the person took it from the queue first.
    fn land_relayed(&mut self, relay: &mut Link, pref: &str) -> bool {
        let gate = self.link.gate.clone();
        let _turn = gate.landing_turn();
        super::people::landed_already(&self.link.journal.entries(), pref)
            || super::people::approve_relayed(relay, self.watch.as_ref(), pref).as_deref()
                == Some("landed")
    }

    /// The forced include sequence's source claim (deep swarm ruling 1): in view `a<i>-in`, under
    /// the stable seed section of the agent's area, the agent creates a claim (a `create` entry
    /// naming the view and the change). Nothing proposes the view before the drain, so the claim
    /// stays in flight for the include and the exclude.
    fn include_source(&mut self) {
        let view = source_view(self.i);
        let k = self.i % AREAS.len();
        let section = self.seed.sections[k].clone();
        let ops = json!([{"op": "create", "type": "claim", "id": "$s", "parent": section,
            "body": format!("Agent {} keeps the include fixture.", self.name())}]);
        let mut e = self.link.entry("create");
        e.view = Some(view.clone());
        // a write in the source view is not a write in the agent's own view
        let own = (self.wrote, self.mine.clone());
        self.briefed_write(e, "create", &[section], ops, k, true);
        (self.wrote, self.mine) = own;
        self.report.views.insert(view);
    }

    /// The forced include (deep swarm ruling 1): the agent includes the claim agent `from`
    /// created in its source view into its own include view `a<i>-ex` (an `include` entry naming
    /// the view, whose reply names the change). With no such claim still in the source view it
    /// finds nothing to include.
    fn forced_include(&mut self, from: usize) {
        let source = source_view(from);
        let who = format!("agent:a{from}");
        let change = self
            .link
            .journal
            .entries()
            .into_iter()
            .rev()
            .filter(|e| e.actor == who && e.act == "create" && e.outcome == Outcome::Ok)
            .filter(|e| e.view.as_deref() == Some(source.as_str()))
            .find_map(|e| e.change);
        let Some(change) = change else {
            return self.skip("include", Skip::NothingToInclude);
        };
        match self.show(&source) {
            Shown::Lost => return,
            Shown::View { changes, .. } if changes.contains(&change) => {}
            Shown::Missing | Shown::View { .. } => {
                return self.skip("include", Skip::NothingToInclude);
            }
        }
        let view = include_view(self.i);
        let mut e = self.link.entry("include");
        e.view = Some(view.clone());
        let args = json!({"op": "include", "view": view, "changes": [change]});
        let named = change.clone();
        self.link.exec(e, "include", "rdy_view", args, |en, v| {
            en.seen = labels_of(&v["on_change"]["tensions"]);
            en.reply = Some(json!({"included": [named]}));
        });
        self.report.views.insert(view);
    }

    /// The forced exclude (deep swarm ruling 1): the agent excludes the change its forced include
    /// brought into its include view (an `exclude` entry naming the view). With no such change
    /// still in that open view it finds nothing to exclude.
    fn forced_exclude(&mut self) {
        let view = include_view(self.i);
        let change = self
            .link
            .journal
            .entries()
            .into_iter()
            .rev()
            .filter(|e| e.actor == self.link.actor && e.act == "include")
            .filter(|e| e.outcome == Outcome::Ok && e.view.as_deref() == Some(view.as_str()))
            .find_map(|e| e.reply?["included"][0].as_str().map(str::to_string));
        let Some(change) = change else {
            return self.skip("exclude", Skip::NothingToExclude);
        };
        match self.show(&view) {
            Shown::Lost => return,
            Shown::View {
                closed: false,
                changes,
                ..
            } if changes.contains(&change) => {}
            Shown::Missing | Shown::View { .. } => {
                return self.skip("exclude", Skip::NothingToExclude);
            }
        }
        let mut e = self.link.entry("exclude");
        e.view = Some(view.clone());
        let args = json!({"op": "exclude", "view": view, "changes": [change]});
        self.link.exec(e, "exclude", "rdy_view", args, |en, v| {
            en.seen = labels_of(&v["on_change"]["tensions"]);
        });
    }

    /// The forced rule fixture (D-JQD5X, the child pack's `check-fixture-key`).
    ///
    /// `Fail`: in view `a<i>-rule`, under the stable seed section of the agent's area, the agent
    /// creates a claim keyed `check-fixture` with no `checked` field (a `check_run` entry naming
    /// the claim), then proposes the view: the version is not ready (`E_RULE_CHECK`).
    ///
    /// `Repair`: the agent sets `checked: true` on that claim with a briefed write in the view (a
    /// `check_run` entry), then proposes the view again: the new version is ready. With no
    /// fixture claim in the view, it finds nothing to check.
    fn rule_fixture(&mut self, step: RuleStep) {
        let view = rule_view(self.i);
        let k = self.i % AREAS.len();
        // a write in the rule view is not a write in the agent's own view: what the agent's own
        // acts read (`wrote`, `mine`) stays as it was
        let own = (self.wrote, self.mine.clone());
        let res = match step {
            RuleStep::Fail => {
                let section = self.seed.sections[k].clone();
                let ops = json!([{"op": "create", "type": "claim", "id": "$x", "parent": section,
                    "body": format!("Agent {} keeps the check fixture.", self.name()),
                    "fields": {"key": FIXTURE_KEY}}]);
                let mut e = self.link.entry("check_run");
                e.view = Some(view.clone());
                e.check = Some(CheckFacts {
                    check: Some(FIXTURE_RULE.to_string()),
                    ..CheckFacts::default()
                });
                let gate = self.link.gate.clone();
                let _act = gate.act_turn();
                let res = self.briefed_write(e, "create", &[section], ops, k, true);
                self.report.views.insert(view.clone());
                res
            }
            RuleStep::Repair => {
                let fixture = self
                    .link
                    .journal
                    .entries()
                    .into_iter()
                    .rev()
                    .filter(|e| e.actor == self.link.actor && e.act == "check_run")
                    .filter(|e| e.outcome == Outcome::Ok && e.view.as_deref() == Some(&view))
                    .find_map(|e| e.block);
                let held = self.held_in(&view).unwrap_or_default();
                let Some(c) = fixture.filter(|_| !held.is_empty()) else {
                    return self.skip("check_run", Skip::NothingToCheck);
                };
                let ops = json!([{"op": "update", "id": c, "fields": {"checked": true}}]);
                let mut e = self.link.entry("check_run");
                e.view = Some(view.clone());
                e.block = Some(c.clone());
                e.check = Some(CheckFacts {
                    check: Some(FIXTURE_RULE.to_string()),
                    ..CheckFacts::default()
                });
                let gate = self.link.gate.clone();
                let _act = gate.act_turn();
                let implements = ("implements", json!([self.decision(k)]));
                self.briefed_write_with(e, "write", &[c], ops, true, Some(&view), implements)
            }
        };
        (self.wrote, self.mine) = own;
        if matches!(res, Res::Ok(_)) {
            self.propose_view(&view);
        }
    }

    /// The forced hold sequence (D-JQD5X QD2).
    ///
    /// `Request`: in view `a<i>-ck`, under the stable seed section of the agent's area, the agent
    /// creates an editorial claim (a `create` entry), proposes the view, and requests an
    /// independent `meaning_preservation` review of that version (a `check_request` entry naming
    /// the request, its case hash and the version). Stable content keeps the policy from landing
    /// it, so the version waits for the person.
    ///
    /// `NewVersion`: the agent proposes the view again, when it still holds changes: a new
    /// version, which inherits no hold.
    fn hold_step(&mut self, step: HoldStep) {
        let view = check_view(self.i);
        match step {
            HoldStep::Request => {
                let k = self.i % AREAS.len();
                let section = self.seed.sections[k].clone();
                let ops = json!([{"op": "create", "type": "claim", "id": "$e", "parent": section,
                    "body": format!("Agent {} words the settlement rule plainly.", self.name())}]);
                let mut e = self.link.entry("create");
                e.view = Some(view.clone());
                let editorial = (
                    "editorial",
                    json!({"class": "clarify", "reason": "swarm: a plainer wording"}),
                );
                // a write in the check view is not a write in the agent's own view
                let own = (self.wrote, self.mine.clone());
                let res = {
                    let gate = self.link.gate.clone();
                    let _act = gate.act_turn();
                    self.briefed_write_with(
                        e,
                        "create",
                        &[section],
                        ops,
                        true,
                        Some("canon"),
                        editorial,
                    )
                };
                (self.wrote, self.mine) = own;
                self.report.views.insert(view.clone());
                if !matches!(res, Res::Ok(_)) {
                    return;
                }
                let Some(pref) = self.propose_view(&view) else {
                    return;
                };
                let check = "meaning_preservation";
                let mut e = self.link.entry("check_request");
                e.view = Some(view);
                e.block = Some(pref.clone());
                let args = json!({"op": "request", "check": check, "subject": pref});
                self.link
                    .exec(e, "check_request", "rdy_review", args, |en, v| {
                        en.check = Some(request_facts(check, v, Some(&pref)));
                    });
            }
            HoldStep::NewVersion => {
                let held = self.held_in(&view).unwrap_or_default();
                if held.is_empty() {
                    return self.skip("check_request", Skip::NothingToCheck);
                }
                self.propose_view(&view);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::m3::M3_FIXTURE;
    use crate::swarm::project;
    use crate::swarm::script::{M3_MAX_CALLS, Route, Scenario};

    fn block(id: &str, text: &str) -> Value {
        json!({"id": id, "text": [{"text": text}]})
    }

    fn panic_message(f: impl FnOnce()) -> String {
        let err = catch_unwind(AssertUnwindSafe(f)).expect_err("the call must panic");
        panic_text(&*err)
    }

    #[test]
    fn sg4_an_even_contra_pair_advises_blocking_with_a_reason() {
        let blocks = [block("b-1", "x CONTRA-2"), block("b-2", "y CONTRA-2")];
        let args = verdict_args(&json!("rq-1"), &json!("h"), &blocks);
        assert_eq!(args["verdict"], "tension");
        assert_eq!(args["severity"], "blocking");
        assert_eq!(args["reason"], "scripted advice CONTRA-2");
        assert_eq!(args["citations"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            (&args["request"], &args["case_hash"]),
            (&json!("rq-1"), &json!("h"))
        );
    }

    #[test]
    fn sg4_an_odd_contra_pair_sends_no_severity_and_no_reason() {
        let blocks = [block("b-1", "x CONTRA-3"), block("b-2", "y CONTRA-3")];
        let args = verdict_args(&json!("rq-1"), &json!("h"), &blocks);
        assert_eq!(args["verdict"], "tension");
        assert_eq!(args["citations"].as_array().map(Vec::len), Some(2));
        let sent = args.as_object().expect("an object");
        assert!(!sent.contains_key("severity"), "{args}");
        assert!(!sent.contains_key("reason"), "{args}");
    }

    #[test]
    fn sg4_a_case_without_one_shared_marker_is_no_tension() {
        for blocks in [
            [block("b-1", "x CONTRA-2"), block("b-2", "y CONTRA-4")],
            [block("b-1", "x CONTRA-2"), block("b-2", "y")],
            [block("b-1", "x"), block("b-2", "y")],
        ] {
            let args = verdict_args(&json!("rq-1"), &json!("h"), &blocks);
            assert_eq!(args["verdict"], "no_tension", "{args}");
            let sent = args.as_object().expect("an object");
            assert!(!sent.contains_key("severity") && !sent.contains_key("citations"));
        }
    }

    /// Ruling task-4.1: the five refusals that were once skipped by their message are refusals
    /// again. Each one is outside the closed table, so the run fails with them.
    #[test]
    fn sg4_a_refusal_is_checked_against_the_table_and_never_skipped_by_its_message() {
        let rows = [
            ("write_no_brief", "E_VIEW_CLOSED", "view \"a0\" is closed"),
            (
                "propose",
                "E_BAD_INPUT",
                "view \"a0\" has no changes to propose",
            ),
            (
                "repin",
                "E_BAD_INPUT",
                "c-1 already pins it; nothing to repin",
            ),
            ("include", "E_BAD_INPUT", "change 1 already landed in 2"),
            ("exclude", "E_BAD_INPUT", "change 1 is not in view \"a0\""),
        ];
        for (act, code, message) in rows {
            let res = Res::Refused(code.to_string(), message.to_string());
            let (outcome, bad) = judge(act, &res);
            assert_eq!(outcome, Outcome::Refused(code.to_string()), "{act}");
            assert_eq!(bad, Some(format!("got {code}: {message}")), "{act}");
        }
        // a refusal the table lists is journaled and does not fail the run
        let res = Res::Refused("E_VIEW_CLOSED".into(), "closed".into());
        assert_eq!(judge("propose", &res).1, None);
    }

    /// ISSUE-3083: the end of the proxy's stream is what makes a call lost, never how soon a
    /// missed deadline was given up on.
    #[test]
    fn nb10_only_the_end_of_the_stream_is_a_lost_call() {
        assert!(server_gone(
            "CRITICAL: the server closed its input (server pid 1 had exited (exit status: 1); x)"
        ));
        assert!(server_gone(
            "CRITICAL: the server closed its output before the reply to request 4 (server pid 1)"
        ));
        assert!(!server_gone(
            "CRITICAL: no reply to request 4 within 30s (server pid 1 was still running; x)"
        ));
        assert!(!server_gone("CRITICAL: no reply within 30s (server pid 1)"));
    }

    #[test]
    fn sg4_a_lost_call_is_accepted_only_in_the_kill_window() {
        assert!(
            may_lose(true, true, 0),
            "the kill has started and has not been survived"
        );
        assert!(!may_lose(true, true, 1), "after the restart");
        assert!(!may_lose(false, false, 0), "no kill is expected");
        assert!(!may_lose(false, false, 1));
        assert!(KillGate::with_kill().expects_kill());
        assert!(!KillGate::new().expects_kill());
    }

    /// Final review M5 (minors item 20): before the run starts its kill, a lost daemon is a
    /// product crash, not the scripted kill.
    #[test]
    fn sg5_a_lost_call_before_the_kill_starts_fails_the_run() {
        assert!(!may_lose(true, false, 0), "the kill has not started");
        let gate = KillGate::with_kill();
        assert!(!gate.is_killing());
        gate.killing();
        assert!(gate.is_killing());
        gate.restarted();
        assert_eq!(gate.epoch(), 1);
    }

    /// Final review M7 (minors item 17): after an ack whose reply the kill cut, the agent does
    /// not know the cursor the daemon persisted.
    #[test]
    fn sg5_a_lost_ack_leaves_the_persisted_cursor_unknown() {
        let old = Some("1.2.0".to_string());
        let new = Some("1.9.0".to_string());
        let ok = Res::Ok(json!({}));
        assert_eq!(persisted_after(old.clone(), true, &ok, new.clone()), new);
        assert_eq!(persisted_after(old.clone(), false, &ok, new.clone()), old);
        assert_eq!(persisted_after(old.clone(), true, &Res::Lost, None), None);
        assert_eq!(persisted_after(old.clone(), false, &Res::Lost, None), old);
        let refused = Res::Refused("E_BAD_INPUT".into(), "past the end".into());
        assert_eq!(persisted_after(old.clone(), true, &refused, None), old);
    }

    /// Final review M7 (minors item 15): a proposal read names the advised tensions it saw.
    #[test]
    fn sg5_a_proposal_read_names_its_advised_tensions() {
        let p = json!({"advised": [
            {"tension": "tn-aaa", "accepted": false},
            {"tension": "tn-bbb", "accepted": true},
        ]});
        assert_eq!(
            advised_labels(&p),
            vec!["tn-aaa".to_string(), "tn-bbb".to_string()]
        );
        assert!(advised_labels(&json!({})).is_empty());
    }

    #[test]
    fn sg4_the_wait_for_a_restart_names_the_seed_and_ends_at_the_restart() {
        let gate = KillGate::with_kill();
        let text = panic_message(|| gate.wait_restarted_for(31, Duration::from_millis(50)));
        assert!(
            text.starts_with("swarm seed 31: the daemon was killed and the run never restarted"),
            "{text}"
        );
        gate.restarted();
        gate.wait_restarted_for(31, Duration::from_millis(50));
        assert_eq!(gate.epoch(), 1);
    }

    /// sg5 (seed 1): a listing's read-time overlaps and landing forms are not tensions of the
    /// event-derived set, so `seen` leaves them out and the log check reads only logged kinds.
    #[test]
    fn sg5_seen_labels_leave_out_read_time_overlaps_and_landing_forms() {
        let rows = json!([
            {"id": "tn-1", "status": "open"},
            {"id": "tn-2", "status": "open", "read_time": true},
            {"id": "tn-3", "status": "open", "proposal": "P-abc@2"},
            {"id": "tn-4", "status": "dismissed"},
            {"id": "tn-5"},
        ]);
        assert_eq!(
            labels_of(&rows),
            vec!["tn-1".to_string(), "tn-5".to_string()]
        );
    }

    /// sg5 (seed 1): two agents that cite one block write different texts, so their claims never
    /// make a `duplicate_definition` of the same normative text, which no drain rule resolves.
    #[test]
    fn sg5_two_agents_cite_one_block_in_different_words() {
        let (a, b) = (cite_text("a", 1, "c-X"), cite_text("b", 1, "c-X"));
        assert_ne!(a, b);
        assert_ne!(cite_text("a", 1, "c-X"), cite_text("a", 2, "c-X"));
        for text in [a, b] {
            assert!(text.contains("{{c-X}}"), "{text}");
            assert!(!text.chars().any(|c| c.is_ascii_digit()), "{text}");
        }
    }

    /// A propose on a view with nothing in it (a write that was undone) is a refusal outside the
    /// table when the executor does not check first: it fails with the seed.
    #[test]
    fn sg4_a_forced_propose_on_an_empty_view_fails_the_run_with_the_seed() {
        let cfg = Config {
            seed: 11,
            agents: 2,
            steps: 12,
            kill_at: None,
        };
        let p = project::build(&cfg);
        let journal = Journal::new();
        let mut link = Link::connect(
            Where::of(&p),
            "agent:a0",
            "a0",
            "writer",
            Some(vec!["payments".to_string()]),
            journal.clone(),
            Arc::new(KillGate::new()),
        );
        let ops = json!([
            {"op": "create", "type": "doc", "id": "$d",
             "fields": {"name": "scratch-forced", "title": "Scratch", "doc_type": "overview"}},
            {"op": "create", "type": "prose", "id": "$p", "parent": "$d", "body": "A note."}
        ]);
        let e = link.entry("write");
        assert!(matches!(
            link.exec(e, "write", "rdy_write", json!({"ops": ops}), |_, _| {}),
            Res::Ok(_)
        ));
        let e = link.entry("undo");
        assert!(matches!(
            link.exec(e, "undo", "rdy_view", json!({"op": "undo"}), |_, _| {}),
            Res::Ok(_)
        ));
        link.step = 3;
        let text = panic_message(|| {
            let e = link.entry("propose");
            link.exec(
                e,
                "propose",
                "rdy_propose",
                json!({"title": "empty"}),
                |_, _| {},
            );
        });
        assert!(
            text.starts_with("swarm seed 11: agent:a0 step 3 (propose) got E_BAD_INPUT"),
            "{text}"
        );
        let last = journal.entries().pop().expect("an entry");
        assert_eq!(
            (last.act, last.outcome),
            ("propose", Outcome::Refused("E_BAD_INPUT".into()))
        );
    }

    /// A read of a view nobody has written to is a refusal the daemon answered: the journal
    /// records `E_NOT_FOUND` for it, never an `Ok` the oracles would count as a read.
    #[test]
    fn sg4_a_show_of_a_missing_view_is_journaled_as_a_refusal() {
        let cfg = Config {
            seed: 12,
            agents: 2,
            steps: 12,
            kill_at: None,
        };
        let p = project::build(&cfg);
        let journal = Journal::new();
        let link = Link::connect(
            Where::of(&p),
            "agent:a0",
            "a0",
            "writer",
            Some(vec!["payments".to_string()]),
            journal.clone(),
            Arc::new(KillGate::new()),
        );
        let mut agent = Agent::new(link, 0, p.seed.clone());
        assert!(matches!(agent.show("nobody-wrote-here"), Shown::Missing));
        let last = journal.entries().pop().expect("an entry");
        assert_eq!(
            (last.act, last.outcome, last.view.as_deref()),
            (
                "view_show",
                Outcome::Refused("E_NOT_FOUND".into()),
                Some("nobody-wrote-here")
            )
        );
    }

    /// Final review M7 (minors item 16): the read a resync makes after a kill is journaled and
    /// held to the closed table, like every other call.
    #[test]
    fn sg5_a_resync_journals_its_read_of_the_view() {
        let cfg = Config {
            seed: 13,
            agents: 2,
            steps: 12,
            kill_at: None,
        };
        let p = project::build(&cfg);
        let journal = Journal::new();
        let link = Link::connect(
            Where::of(&p),
            "agent:a0",
            "a0",
            "writer",
            Some(vec!["payments".to_string()]),
            journal.clone(),
            Arc::new(KillGate::new()),
        );
        let mut agent = Agent::new(link, 0, p.seed.clone());
        // a write the kill may have cut: the view may not exist
        agent.wrote = true;
        agent.resync();
        let last = journal
            .entries()
            .pop()
            .expect("the resync's read is journaled");
        assert_eq!(
            (last.act, last.outcome, last.view.as_deref()),
            (
                "view_show",
                Outcome::Refused("E_NOT_FOUND".into()),
                Some("a0")
            )
        );
    }

    /// Final review M7 (minors item 15): a briefing names the open tensions it lists, so the
    /// log check holds them to the log too.
    #[test]
    fn sg5_a_briefing_names_the_tensions_it_lists() {
        let cfg = Config {
            seed: 14,
            agents: 2,
            steps: 12,
            kill_at: None,
        };
        let p = project::build(&cfg);
        let journal = Journal::new();
        let link = Link::connect(
            Where::of(&p),
            "agent:a0",
            "a0",
            "writer",
            Some(vec!["payments".to_string()]),
            journal.clone(),
            Arc::new(KillGate::new()),
        );
        let mut agent = Agent::new(link, 0, p.seed.clone());
        let claim = p.seed.claims[0].clone();
        let (token, _) = agent
            .brief_call(std::slice::from_ref(&claim))
            .expect("a briefing");
        // an update of a stable claim with no justification opens `unjustified_change`
        let ops = json!([{"op": "update", "id": claim, "body": "The ledger rule first changes."}]);
        let e = agent.link.entry("write");
        let res = agent.write_call(e, "write", json!({"ops": ops, "brief": token}));
        assert!(matches!(res, Res::Ok(_)));
        let opened = journal.entries().pop().expect("the write").seen;
        assert!(!opened.is_empty(), "the write opened a tension");
        agent
            .brief_call(std::slice::from_ref(&claim))
            .expect("a briefing");
        let briefed = journal.entries().pop().expect("the briefing");
        assert_eq!(briefed.act, "brief");
        for label in &opened {
            assert!(
                briefed.seen.contains(label),
                "{label} in {:?}",
                briefed.seen
            );
        }
    }

    /// FAC-1608: the daemon is killed between an agent's steps, and the agent's next act makes no
    /// call. The scenario of that step still runs whole on the restarted daemon: no setup call
    /// of it is cut by the kill.
    #[test]
    fn sg5_a_scenario_after_the_kill_runs_on_the_restarted_daemon() {
        let cfg = Config {
            seed: 15,
            agents: 2,
            steps: 12,
            kill_at: Some(0),
        };
        let p = Arc::new(project::build(&cfg));
        let journal = Journal::new();
        let gate = Arc::new(KillGate::with_kill());
        let pace: Pace = {
            let (p, gate) = (p.clone(), gate.clone());
            Arc::new(move |step| {
                if step == 1 {
                    gate.killing();
                    p.served.kill9();
                    gate.restarted();
                }
            })
        };
        let (subject, slot) = Route::MovedCard.subject();
        let moved = Scenario {
            route: Route::MovedCard,
            subject,
            slot,
            agent: 0,
            step: 1,
            partner: None,
            person: Route::MovedCard.needs_person(),
            max_calls: M3_MAX_CALLS,
        };
        let hooks = AgentHooks {
            pace: Some(pace),
            m3: M3Hooks {
                scenarios: vec![moved],
                before_call: None,
            },
            ..AgentHooks::default()
        };
        // the agent has included nothing, so the exclude skips and makes no call
        let acts = vec![
            Act::Read {
                target: Pick::Seed(0),
            },
            Act::Exclude { forced: false },
        ];
        spawn_paced(&p, &cfg, 0, acts, journal.clone(), gate.clone(), hooks)
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e));
        assert_eq!(gate.epoch(), 1, "the daemon was killed");
        let entries = journal.entries();
        let skipped: Vec<&Entry> = entries.iter().filter(|e| e.act == "exclude").collect();
        assert_eq!(skipped.len(), 1, "{entries:#?}");
        assert_eq!(skipped[0].outcome, Outcome::Skipped, "{entries:#?}");
        let cut: Vec<&Entry> = entries
            .iter()
            .filter(|e| e.act == M3_FIXTURE && e.outcome == Outcome::Lost)
            .collect();
        assert!(cut.is_empty(), "the kill cut a setup call: {cut:#?}");
        let attempts: Vec<&Outcome> = entries
            .iter()
            .filter(|e| e.act == "m3_moved_card")
            .map(|e| &e.outcome)
            .collect();
        assert_eq!(
            attempts,
            [&Outcome::Refused("E_PROPOSAL_MOVED".into()), &Outcome::Ok],
            "{entries:#?}"
        );
    }
}
