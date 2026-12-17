//! Shared state, limits and helpers of every tool family.

use crate::read_page;
use rdy_engine::engine::Engine;
use rdy_engine::signing_crypto::{SigningAgent, UnavailableAgent};
use rdy_engine::*;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

pub const E_NO_SESSION: &str = "E_NO_SESSION";

/// A daemon of the same version and another build serves this client (D-CCC6E).
pub const W_DAEMON_BUILD: &str = "W_DAEMON_BUILD";

/// A call lacks the current value from its tool's ruleset (D-Y18E1). The call still runs.
pub const W_KUNGFU: &str = "W_KUNGFU";

/// The most ops one `rdy_write` may carry.
pub const MAX_OPS_PER_WRITE: usize = 5_000;

/// The longest JSON-RPC request line rdy reads, on every transport: stdio, the proxy and the daemon's MCP socket.
pub const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;

/// The largest asset (decoded bytes) `rdy_asset` accepts.
pub const MAX_ASSET_BYTES: usize = 64 * 1024 * 1024;

/// Room left in a request line for the JSON-RPC envelope around an asset's base64.
pub const REQUEST_ENVELOPE_MARGIN: usize = 4096;

/// The largest asset (raw bytes) whose base64 fits in one stdio request line with its envelope;
/// over stdio this, not [`MAX_ASSET_BYTES`], is the effective limit.
pub const MAX_ASSET_BYTES_STDIO: usize = (MAX_REQUEST_BYTES - REQUEST_ENVELOPE_MARGIN) / 4 * 3;

/// `rdy_schema`'s note on the request-line limit, the same on both transports.
pub const TRANSPORT_NOTE: &str = "one request is one JSON line of at most 16 MiB (request_bytes); the daemon's socket carries the same line limit as stdio (socket_line_bytes), so asset_bytes_stdio, the largest asset whose base64 fits in one line, binds on both";

pub use rdy_engine::tool_reads::MAX_TOKENS_LIMIT;

pub(super) fn limit(what: impl Into<String>, fix: impl Into<String>) -> RdyError {
    RdyError::new(E_LIMIT, what, fix)
}

pub(crate) use rdy_engine::tool_reads::check_tokens;

pub struct McpState {
    /// The one door to the project: reads from the published state, writes on the writer.
    pub engine: Arc<dyn Engine>,
    pub session: Option<Session>,
    pub view: String,
    /// The daemon's id for this connection (`SessionId.0`); `None` for stdio.
    pub sid: Option<u64>,
    /// The pack generation this session has heard of (its `pack_changed` notice).
    pub seen_gen: u64,
    /// The block warnings this session has reported, as `(code, block)` (adv1, D-S033V): a block's
    /// warning of one code is shown once per session, whatever its message. Cleared by a
    /// successful `rdy_session`.
    pub reported: std::collections::BTreeSet<(String, String)>,
    /// The cut reads this session can page on, by token (rpag1). In memory only.
    pub reads: read_page::ReadRegistry,
    /// Who holds this session's review leases: the daemon's session id (`RdyServer::new` sets it
    /// from `sid`), else a process-unique owner.
    pub lease_owner: u64,
    /// The sessions connected to this server (ib10): `rdy_session` tells it who this one is.
    /// `RdyServer::new` sets the shared hub; `McpState::new` starts with a hub of its own.
    pub hub: Arc<crate::notify::NotifyHub>,
    /// The caller's SSH agent: the process at the other end of this session. `McpState::new`
    /// starts with none ([`UnavailableAgent`]); `RdyServer::with_agent` sets it.
    pub agent: Arc<dyn SigningAgent>,
    /// D-4PHYQ: the actor and run this connection is bound to: the first valid explicit claim,
    /// by `rdy_session` or `_meta`. Set once, for the connection's life.
    pub bound: Option<crate::claims::Key>,
    /// What the running call's `_meta` states, while the call runs ([`crate::claims::enter`]).
    pub claim: Option<crate::claims::Asked>,
    /// This connection's client is another build of the daemon's version (D-CCC6E); `None` when
    /// it is not, and with no daemon.
    pub build_warning: Option<DaemonBuildWarning>,
    /// The warning this call's reply carries, once taken: its size is reserved in the reply.
    pub build_warning_due: Option<Value>,
    /// The project's local count of kungfu misses (D-Y18E1). `RdyServer::new` sets it; a session
    /// with no recorder counts nothing and works the same.
    pub kungfu_counts: Option<rdy_engine::kungfu_counts::Recorder>,
    /// The serving project's kungfu values (D-FPHWP), read from its secret on first use and shared
    /// by the states of one server ([`crate::kungfu::values`]).
    pub kungfu_values: crate::kungfu::Values,
    /// mht3: this state serves MCP over HTTP: one actor and run's state, or one claimless
    /// request's. An HTTP request binds no connection, so a claim disagreement has its own words.
    pub http: bool,
    /// The fixed tool listing this connection started with (D-PJE1F). It changes discovery only;
    /// `rdy_instructions` reads it to say which delivered tools are unlisted.
    pub tool_set: rdy_engine::mcp_tools::ToolSet,
}

/// What W_DAEMON_BUILD names; the daemon gives it to the session it serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonBuildWarning {
    pub version: String,
    pub daemon_build: String,
    pub client_build: String,
}

impl DaemonBuildWarning {
    /// The warning as a reply's `warnings` array carries it.
    pub fn to_json(&self) -> Value {
        json!({
            "code": W_DAEMON_BUILD,
            "message": format!(
                "the running daemon is another build of rdy {} ({}); this client is build {}",
                self.version, self.daemon_build, self.client_build
            ),
            "fix": "close the other clients; the daemon then restarts on this build. Or run rdy serve --stop",
        })
    }

    /// The tokens the warning takes in a reply, with its `warnings` key.
    pub fn tokens(&self) -> usize {
        (self.to_json().to_string().len() + r#","warnings":[]"#.len()).div_ceil(4)
    }
}

impl McpState {
    pub fn new(engine: Arc<dyn Engine>) -> McpState {
        let seen_gen = engine.pack_generation();
        McpState {
            engine,
            session: None,
            view: "work".into(),
            sid: None,
            seen_gen,
            reported: Default::default(),
            reads: Default::default(),
            lease_owner: rdy_engine::semantic::lease::LeaseRegistry::local_owner(),
            hub: crate::notify::NotifyHub::new(),
            agent: Arc::new(UnavailableAgent),
            bound: None,
            claim: None,
            build_warning: None,
            build_warning_due: None,
            kungfu_counts: None,
            kungfu_values: Default::default(),
            http: false,
            tool_set: rdy_engine::mcp_tools::ToolSet::full(),
        }
    }

    /// This session's id in the hub: the daemon's session id, else the process-unique owner.
    pub fn hub_sid(&self) -> u64 {
        self.sid.unwrap_or(self.lease_owner)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdParams {
    /// A block id or a path. rdy_context also takes `id@version` or a whole ref line `[id@version] …`, and reads under that version; it also takes `<alias>:<id>`, a block cited from a linked project, which it reads without history.
    pub id: String,
    /// "canon", a view name (an existing view, or your session's), "tag:<version>", "landing:<id>", "proposal:P-<id>@<n>" or "view:<name>". Defaults to the session view.
    pub scope: Option<String>,
    /// rdy_impact only: traversal depth (default 3).
    pub depth: Option<u32>,
    pub max_tokens: Option<usize>,
}

pub fn error_json(e: &RdyError) -> Value {
    serde_json::to_value(e)
        .unwrap_or_else(|_| json!({"code": e.code, "message": e.message, "fix": e.fix}))
}

/// adv1, D-S033V: drop the block warnings this session already reported and count them in
/// `warnings_repeated`. A block warning is a `W_` warning that names a block; its identity is
/// that block and its code, so a new message of a spent identity is a repeat. A call tells the
/// messages of an identity it reports first all together, and its own exact repeats are counted.
/// A warning that names no block (a protocol or project warning) and anything that is not a
/// warning is never dropped. The `warnings` array stays, possibly empty.
pub(crate) fn report_once(st: &mut McpState, mut v: Value) -> Value {
    let Some(warnings) = v.get_mut("warnings").and_then(Value::as_array_mut) else {
        return v;
    };
    // the identities this call is first to tell, and the messages it has told of them
    let mut opened = std::collections::BTreeSet::new();
    let mut told = std::collections::BTreeSet::new();
    let mut dropped = 0u64;
    warnings.retain(|w| {
        let (code, block) = (w["code"].as_str().unwrap_or(""), w["block"].as_str());
        let Some(block) = block.filter(|b| !b.is_empty() && code.starts_with("W_")) else {
            return true;
        };
        let identity = (code.to_string(), block.to_string());
        let message = w["message"].as_str().unwrap_or("").to_string();
        if st.reported.insert(identity.clone()) {
            opened.insert(identity.clone());
        }
        // an earlier call told an identity not in `opened`: nothing more of it
        let fresh = opened.contains(&identity) && told.insert((identity, message));
        if !fresh {
            dropped += 1;
        }
        fresh
    });
    if dropped > 0 {
        v["warnings_repeated"] = json!(dropped);
    }
    v
}

/// The refusal of a call with no session: no claim, and none bound.
pub(crate) fn no_session() -> RdyError {
    RdyError::new(
        E_NO_SESSION,
        "no session",
        "state rdy/actor and rdy/run in _meta, or call rdy_session with your actor, run and role, then resend the call",
    )
}

pub(crate) fn session(st: &McpState) -> Result<Session, RdyError> {
    st.session.clone().ok_or_else(no_session)
}

/// The scope a tool reads, resolved on the state the tool reads (`read`), so that a view created
/// by a later publish is never accepted here and then read on a state without it. `view` is the
/// session view `s` resolves against, and the scope when `s` is none.
pub(crate) use rdy_engine::tool_reads::scope_of;

pub(super) use rdy_engine::tool_reads::read_target;

#[cfg(test)]
mod tests {
    use super::*;
    use rdy_engine::engine::Local;

    fn state() -> (tempfile::TempDir, McpState) {
        let dir = tempfile::tempdir().unwrap();
        let r = Rdy::init(dir.path(), "rdy-standard").unwrap();
        (dir, McpState::new(Arc::new(Local::new(r))))
    }

    fn warning(code: &str, block: Option<&str>, message: &str) -> Value {
        json!({"code": code, "block": block, "message": message, "fix": "fix it"})
    }

    fn reply(warnings: Vec<Value>) -> Value {
        json!({"change": "ch-1", "warnings": warnings})
    }

    fn messages(v: &Value) -> Vec<&str> {
        v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["message"].as_str().unwrap())
            .collect()
    }

    /// wonce1: a block's warning of one code is shown once per session, whatever its message.
    #[test]
    fn wonce1_the_message_is_not_part_of_the_identity() {
        let (_d, mut st) = state();
        let first = report_once(
            &mut st,
            reply(vec![warning("W_CARD_WORDS", Some("d-1"), "one")]),
        );
        assert_eq!(messages(&first), ["one"]);
        assert!(first.get("warnings_repeated").is_none(), "{first}");
        let again = report_once(
            &mut st,
            reply(vec![warning("W_CARD_WORDS", Some("d-1"), "two")]),
        );
        assert!(messages(&again).is_empty(), "{again}");
        assert_eq!(again["warnings_repeated"], 1, "{again}");
        assert!(again["warnings"].is_array(), "the key stays: {again}");
        // the same words again are a repeat too
        let same = report_once(
            &mut st,
            reply(vec![warning("W_CARD_WORDS", Some("d-1"), "one")]),
        );
        assert_eq!(same["warnings_repeated"], 1, "{same}");
    }

    /// wonce1: every warning code that names a block is deduplicated, not a fixed list of them.
    #[test]
    fn wonce1_every_block_warning_code_is_deduplicated() {
        let (_d, mut st) = state();
        let codes = [
            "W_SKELETON_MISSING",
            "W_CARD_WORDS",
            "W_AS_BUILT_OVERRIDE",
            "W_REPIN_NOOP",
            "W_INSTRUCTION_SELECTOR",
            "W_BRIEF_STALE",
        ];
        let all = || codes.iter().map(|c| warning(c, Some("d-1"), "m")).collect();
        let first = report_once(&mut st, reply(all()));
        assert_eq!(messages(&first).len(), codes.len(), "{first}");
        let again = report_once(&mut st, reply(all()));
        assert!(messages(&again).is_empty(), "{again}");
        assert_eq!(again["warnings_repeated"], codes.len(), "{again}");
    }

    /// wonce1: the block and the code each make a new identity, on their own.
    #[test]
    fn wonce1_a_new_block_or_a_new_code_is_shown() {
        let (_d, mut st) = state();
        report_once(
            &mut st,
            reply(vec![warning("W_CARD_WORDS", Some("d-1"), "m")]),
        );
        let other_block = report_once(
            &mut st,
            reply(vec![warning("W_CARD_WORDS", Some("d-2"), "m")]),
        );
        assert_eq!(messages(&other_block), ["m"], "{other_block}");
        assert!(
            other_block.get("warnings_repeated").is_none(),
            "{other_block}"
        );
        let other_code = report_once(
            &mut st,
            reply(vec![warning("W_REPIN_NOOP", Some("d-1"), "m")]),
        );
        assert_eq!(messages(&other_code), ["m"], "{other_code}");
        // all three identities are spent now, in any message
        let all = report_once(
            &mut st,
            reply(vec![
                warning("W_CARD_WORDS", Some("d-1"), "x"),
                warning("W_CARD_WORDS", Some("d-2"), "y"),
                warning("W_REPIN_NOOP", Some("d-1"), "z"),
                warning("W_REPIN_NOOP", Some("d-2"), "z"),
            ]),
        );
        assert_eq!(messages(&all), ["z"], "only the new identity: {all}");
        assert_eq!(all["warnings_repeated"], 3, "{all}");
    }

    /// wonce1: one call tells a block's warnings of one code together, once each, and says no
    /// more of them later; its own exact repeats are counted.
    #[test]
    fn wonce1_one_call_reports_each_message_of_a_new_identity_once() {
        let (_d, mut st) = state();
        let first = report_once(
            &mut st,
            reply(vec![
                warning("W_SKELETON_MISSING", Some("d-1"), "Summary"),
                warning("W_SKELETON_MISSING", Some("d-1"), "Goals"),
                warning("W_SKELETON_MISSING", Some("d-1"), "Summary"),
            ]),
        );
        assert_eq!(messages(&first), ["Summary", "Goals"], "{first}");
        assert_eq!(first["warnings_repeated"], 1, "{first}");
        let later = report_once(
            &mut st,
            reply(vec![warning(
                "W_SKELETON_MISSING",
                Some("d-1"),
                "Constraints",
            )]),
        );
        assert!(messages(&later).is_empty(), "{later}");
        assert_eq!(later["warnings_repeated"], 1, "{later}");
    }

    /// wonce1: the order of what is kept, and the count of what is not, with other warnings
    /// between.
    #[test]
    fn wonce1_the_kept_warnings_keep_their_order_and_the_count_is_exact() {
        let (_d, mut st) = state();
        report_once(
            &mut st,
            reply(vec![warning("W_CARD_WORDS", Some("d-1"), "m")]),
        );
        let v = report_once(
            &mut st,
            reply(vec![
                warning("W_CARD_WORDS", Some("d-1"), "a"),
                warning("W_CARD_WORDS", Some("d-3"), "b"),
                warning("W_CARD_WORDS", Some("d-1"), "c"),
                warning("W_CARD_WORDS", Some("d-2"), "d"),
            ]),
        );
        assert_eq!(messages(&v), ["b", "d"], "{v}");
        assert_eq!(v["warnings_repeated"], 2, "{v}");
        assert_eq!(v["change"], "ch-1");
    }

    /// wonce1: a warning that names no block is a protocol or project warning: it comes with
    /// every reply that has it, and is never counted. So is a code that is not a warning's.
    #[test]
    fn wonce1_warnings_that_name_no_block_are_never_suppressed() {
        let (_d, mut st) = state();
        let protocol = || {
            reply(vec![
                warning(W_KUNGFU, None, "a ruleset covers this action"),
                warning(W_DAEMON_BUILD, None, "another build"),
                warning("W_CONFIG_UNKNOWN", None, "unknown key"),
                warning("W_HUB_FLOOR", Some(""), "empty block"),
                json!({"code": "W_NO_BLOCK_KEY", "message": "no key at all"}),
                warning("E_STALE_BASE", Some("d-1"), "an error is no warning"),
            ])
        };
        for _ in 0..3 {
            let v = report_once(&mut st, protocol());
            assert_eq!(messages(&v).len(), 6, "{v}");
            assert!(v.get("warnings_repeated").is_none(), "{v}");
        }
    }

    /// wonce1: a reply with no warnings is its own.
    #[test]
    fn wonce1_a_reply_without_warnings_is_unchanged() {
        let (_d, mut st) = state();
        for v in [
            json!({"change": "ch-1"}),
            json!({"warnings": []}),
            json!({"warnings": "none"}),
        ] {
            assert_eq!(report_once(&mut st, v.clone()), v);
        }
    }

    /// wonce1: a session of its own hears each warning again, and a state of its own has no
    /// memory of another's.
    #[test]
    fn wonce1_a_new_session_and_another_state_hear_again() {
        let (_d, mut one) = state();
        let (_e, mut two) = state();
        let w = || reply(vec![warning("W_CARD_WORDS", Some("d-1"), "m")]);
        assert_eq!(messages(&report_once(&mut one, w())), ["m"]);
        assert_eq!(messages(&report_once(&mut two, w())), ["m"]);
        assert!(messages(&report_once(&mut one, w())).is_empty());
        crate::tools::rdy_session(
            &mut one,
            serde_json::from_value(
                json!({"actor": "agent:wonce", "run": "wonce-1", "role": "writer"}),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(messages(&report_once(&mut one, w())), ["m"]);
        assert!(messages(&report_once(&mut one, w())).is_empty());
        assert!(messages(&report_once(&mut two, w())).is_empty());
    }
}
