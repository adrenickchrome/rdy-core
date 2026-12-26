//! rdy_session, rdy_overview and rdy_tags: the session, the overview and the tags.

use super::*;
use rdy_engine::engine::open_report_json;
use rdy_engine::pending::PendingQuery;
use rdy_engine::tool_reads::{OverviewHost, OverviewTree, overview_reply_in, tags_reply};
use rdy_engine::*;
use rdy_model::Role;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionParams {
    /// Who is acting: this agent's own actor, e.g. "agent:designer" (a human actor is refused).
    pub actor: String,
    /// The run this agent belongs to; also the default view name.
    pub run: Option<String>,
    /// reader, writer or reviewer.
    #[serde(default = "writer")]
    pub role: String,
    /// Override the default view for writes. A reader may pass "canon" to read canon by default.
    pub view: Option<String>,
    /// Areas this session watches for landings, persisted with its inbox cursor; [] clears them (the areas of the blocks you change apply).
    pub areas: Option<Vec<String>>,
    /// The harness session id the rules hook printed: rdy pairs it with this actor and run, so a compaction retires the session's rules.
    pub harness_session: Option<String>,
    /// The profiles of this agent, such as reviewer: each ruleset with a matching profile:<name> selector arrives in full from rdy_instructions. [] clears them.
    pub profile: Option<Vec<String>>,
}

/// The levels of the tree `rdy_overview` returns when the call names no `depth` (D-S033V).
pub const OVERVIEW_DEFAULT_DEPTH: u32 = 2;

/// The most levels `rdy_overview` may return: how deep folders may nest.
pub use rdy_engine::tool_reads::OVERVIEW_MAX_DEPTH;

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OverviewParams {
    /// "canon", a view name (an existing view, or your session's), "tag:<version>", "landing:<id>", "proposal:P-<id>@<n>" or "view:<name>". Defaults to the session view.
    pub scope: Option<String>,
    /// Open the tree at a folder or doc: an id, key or path. A doc comes back alone.
    pub path: Option<String>,
    /// How many levels of the tree to return, 1 to 32 (default 2).
    pub depth: Option<u32>,
    pub max_tokens: Option<usize>,
}

/// The role of a session that names none (D-4PHYQ).
fn writer() -> String {
    "writer".into()
}

/// The fix of an agent session's human claim over MCP (D-ME2C0): the CLI's names RDY_ACTOR.
pub(crate) const MCP_HUMAN_CLAIM_FIX: &str =
    "claim your own agent: actor, and relay the person's words with rdy_answer";

/// What [`checked_session`] accepts: the session, its role and its view, and the profiles the
/// arguments claim (D-5HE10), `None` when they name none.
pub(crate) struct Checked {
    pub session: Session,
    pub role: Role,
    pub view: String,
    pub profile: Option<Vec<String>>,
}

/// The checks of `rdy_session`'s arguments, in order, before anything changes: the role, the
/// harness session, the profile names (D-5HE10), the view's form, the agent claim (D-ME2C0),
/// the claim against the call's `_meta` and the connection's (D-4PHYQ), and canon as a reader's
/// view only (ses1). The projectless server ([`crate::bootstrap`]) runs the same checks.
pub(crate) fn checked_session(
    p: &SessionParams,
    bound: Option<&crate::claims::Key>,
    stated: Option<&crate::claims::Asked>,
) -> Result<Checked, RdyError> {
    checked_session_with(p, bound, stated, crate::claims::mismatch)
}

/// [`checked_session`] whose claim disagreement is `mismatch`: an HTTP request binds no
/// connection, so its refusal is [`crate::claims::http_mismatch`].
pub(crate) fn checked_session_with(
    p: &SessionParams,
    bound: Option<&crate::claims::Key>,
    stated: Option<&crate::claims::Asked>,
    mismatch: fn() -> RdyError,
) -> Result<Checked, RdyError> {
    let role = crate::claims::parse_role(&p.role)?;
    // D-CDC9J: the harness session's form, before anything changes
    if let Some(id) = &p.harness_session {
        rdy_engine::kungfu_session::check_harness_session(id)?;
    }
    let profile = p
        .profile
        .as_deref()
        .map(crate::claims::parse_profiles)
        .transpose()?;
    // D-CQMA4: the views of re-affirmation and adopt cards' landings are private
    if let Some(v) = p
        .view
        .as_deref()
        .filter(|v| rdy_engine::is_reserved_view(v))
    {
        return Err(rdy_engine::reserved_view_error(v));
    }
    if let Some(v) = p.view.as_deref().filter(|v| v.contains(':')) {
        return Err(RdyError::new(
            E_RESERVED_VIEW,
            format!("view names cannot contain ':' ({v:?})"),
            "pick a view name without ':'",
        ));
    }
    // D-ME2C0: MCP is an agent surface; a human actor here is a claim, with its MCP fix
    let session = crate::claims::agent_session(p.actor.clone(), p.run.clone(), role)?;
    // D-4PHYQ: the arguments are a claim; the call's `_meta` claim and the connection's agree
    let key = (session.actor.clone(), session.run.clone());
    crate::claims::check_claim(bound, stated, &key).map_err(|_| mismatch())?;
    let view = p.view.clone().unwrap_or_else(|| session.default_view());
    // ses1: a reader may read canon by default; a session that writes needs a view of its own
    if view == "canon" && role != Role::Reader {
        return Err(RdyError::new(
            E_RESERVED_VIEW,
            "canon cannot be a writer's or reviewer's session view",
            "pick another view name; only a reader session may use canon",
        ));
    }
    Ok(Checked {
        session,
        role,
        view,
        profile,
    })
}

pub fn rdy_session(st: &mut McpState, p: SessionParams) -> Result<Value, RdyError> {
    // compiled only for this crate's own tests: a release binary has no hook and reads no env
    #[cfg(test)]
    if p.actor == "__rdy_test_panic__" {
        panic!("test hook: deliberate panic")
    }
    let mismatch = if st.http {
        crate::claims::http_mismatch
    } else {
        crate::claims::mismatch
    };
    let Checked {
        session,
        role,
        view,
        profile,
    } = checked_session_with(&p, st.bound.as_ref(), st.claim.as_ref(), mismatch)?;
    let key = (session.actor.clone(), session.run.clone());
    // the configured person is resolved before anything changes: a refusal (an unreadable config,
    // an actor outside the form) leaves the earlier session, view and subscription as they were
    let person = human_actor_for_env(&st.engine.root())?;
    // the settings have room before anything is written
    let hub = std::sync::Arc::clone(&st.hub);
    hub.claims().check_room(&key)?;
    // ib3: the subscription is written before the session is set, so a refused area leaves the
    // earlier session as it was
    let sub = rdy_engine::inbox::sub::subscribe(&*st.engine, &session, p.areas)?;
    // the session's role and view are saved for its actor and run (the protocol's door binds
    // the connection to them: `claims::call`)
    let dedupe = st.claim.as_ref().and_then(crate::claims::Asked::dedupe);
    hub.claims().save(&key, view.clone(), role, dedupe)?;
    // D-5HE10: a call without `profile` keeps the saved list; a changed one owes the reminder
    if let Some(list) = profile {
        hub.claims().save_profile(&key, list);
    }
    // D-CDC9J: the harness session stated here or in the call's `_meta` pairs with the session
    let stated = st
        .claim
        .as_ref()
        .and_then(crate::claims::Asked::harness_session)
        .map(str::to_string);
    for id in p.harness_session.iter().chain(stated.iter()) {
        crate::claims::pair(st, id, &key);
    }
    hub.identify(st.hub_sid(), &session.actor, session.run.as_deref());
    st.view = view;
    st.session = Some(session);
    st.reported.clear();
    let read = st.engine.read();
    // FW-PC1: the cadence the agent follows, and the count under cadence `changes`
    let cadence = read.propose_cadence();
    let mut propose = json!({ "cadence": cadence.as_str() });
    if cadence == ProposeCadence::Changes {
        propose["changes"] = json!(read.propose_changes());
    }
    let mut out = json!({
        "view": st.view, "role": p.role, "areas": sub.areas, "propose": propose,
    });
    add_profile(&mut out, &hub, &key);
    // s-4A488: what waits for the person, so the agent checks the queue at session start. The
    // count never hides a snoozed item; a queue that cannot be read does not fail the session.
    let query = PendingQuery {
        person,
        ..PendingQuery::default()
    };
    // final review fix round 1 (R6): both counts are of the whole queue, past its cap too
    match read.pending_counts(&query) {
        Ok(c) => {
            out["pending"] = json!({"items": c.items, "blocking": c.blocking});
        }
        Err(e) => {
            out["pending"] = json!({"items": 0, "blocking": 0});
            out["pending_error"] = json!(format!("{}: {}", e.code, e.message));
        }
    }
    // R-P6: a config key rdy does not know is a warning, never silence
    let warnings = rdy_engine::config_levels::config_warnings_for_env(&st.engine.root());
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
    // D-S033V: the overview `rdy_overview` gives at its defaults, so a first task needs no call
    // for it. The session is set by now: an overview that cannot be read is `null` with its
    // reason, and never undoes the session.
    let owed = owed_build_warning_tokens(st, &key);
    match overview(st, &OverviewParams::default(), owed) {
        Ok(o) => out["overview"] = o,
        Err(e) => {
            out["overview"] = Value::Null;
            out["overview_error"] = json!(format!("{}: {}", e.code, e.message));
        }
    }
    Ok(out)
}

/// Puts the profiles saved for `key` on `rdy_session`'s reply, when the list is not empty.
pub(crate) fn add_profile(
    out: &mut Value,
    hub: &crate::notify::NotifyHub,
    key: &crate::claims::Key,
) {
    let saved = hub.claims().get(key).map(|s| s.profile).unwrap_or_default();
    if !saved.is_empty() {
        out["profile"] = json!(saved);
    }
}

/// The tokens of the build warning (D-CCC6E) the reply of `rdy_session` is about to carry. A
/// connection's first session binds it only as it ends, so the warning is not yet taken while
/// the overview is built: its size is reserved here, as a taken warning's is.
fn owed_build_warning_tokens(st: &McpState, key: &crate::claims::Key) -> usize {
    if let Some(w) = &st.build_warning_due {
        return tokens_of(w) + 4;
    }
    match &st.build_warning {
        Some(w)
            if st.bound.is_none()
                && !st
                    .hub
                    .claims()
                    .get(key)
                    .is_some_and(|s| s.daemon_build_warned) =>
        {
            w.tokens()
        }
        _ => 0,
    }
}

pub fn rdy_overview(st: &mut McpState, p: OverviewParams) -> Result<Value, RdyError> {
    // a build warning this reply will carry is whole and outside the fit, as the carried ones
    let warning_tokens = st
        .build_warning_due
        .as_ref()
        .map_or(0, |w| tokens_of(w) + 4);
    overview(st, &p, warning_tokens)
}

/// The reply of `rdy_overview` for `p`; `warning_tokens` is the build warning the reply carries
/// after it, whole and outside the fit. The tree is checked and opened in the selected scope,
/// after the reserve for what the reply carries is counted.
fn overview(
    st: &mut McpState,
    p: &OverviewParams,
    warning_tokens: usize,
) -> Result<Value, RdyError> {
    check_tokens(p.max_tokens)?;
    let s = session(st)?;
    let st_ = st.engine.read();
    // ain4: the reminder this reply carries, whole and outside the fit, as the warnings
    let reminder_tokens = if super::reminder_due(st, &s) {
        super::REMINDER_TOKENS
    } else {
        0
    };
    let host = OverviewHost {
        session: Some((s.actor.clone(), st.view.clone())),
        daemon: st
            .engine
            .daemon_identity()
            .map(|(v, b)| format!("rdy {v} build {b}")),
        open_report: Some(open_report_json(&st.engine.open_report())),
        mcp_http: st.engine.mcp_http().map(|h| h.to_json()),
        outside_tokens: warning_tokens + reminder_tokens,
    };
    let tree = OverviewTree {
        path: p.path.as_deref(),
        depth: Some(p.depth.unwrap_or(OVERVIEW_DEFAULT_DEPTH)),
    };
    let mut out = overview_reply_in(
        &st_,
        &st.view,
        &p.scope,
        Some(read_tokens(p.max_tokens)),
        &host,
        &tree,
    )?;
    // D-CRXNA: each upgrade backup beside the store with its size, as `rdy status` lists them;
    // a local fact added whole, like the warnings. None, no member
    if let Some(b) = rdy_engine::maintenance::backups_json(&st.engine.root()) {
        out["upgrade_backups"] = b;
    }
    if reminder_tokens > 0 {
        super::add_reminder(&mut out);
    }
    // D-Y18E1: the local kungfu summary, from the recorder's memory snapshot, after the bounded
    // content. It describes the current local project at every content scope and waits for no flush.
    if let Some(line) = st
        .kungfu_counts
        .as_ref()
        .and_then(|r| rdy_engine::kungfu_counts::summary_line(&r.summary()))
    {
        out["kungfu"] = Value::String(line);
    }
    Ok(out)
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TagsParams {}

pub fn rdy_tags(st: &mut McpState, _p: TagsParams) -> Result<Value, RdyError> {
    session(st)?;
    tags_reply(&st.engine.read(), &None)
}
