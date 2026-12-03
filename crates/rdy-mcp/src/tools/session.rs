//! rdy_session, rdy_overview and rdy_tags: the session, the overview and the tags.

use super::*;
use rdy_engine::engine::open_report_json;
use rdy_engine::pending::PendingQuery;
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
}

/// The role of a session that names none (D-4PHYQ).
fn writer() -> String {
    "writer".into()
}

fn depth_of(nodes: &[TreeNode]) -> usize {
    nodes
        .iter()
        .map(|n| 1 + depth_of(&n.children))
        .max()
        .unwrap_or(0)
}

fn count_nodes(ns: &[TreeNode]) -> usize {
    ns.iter()
        .map(|n| 1 + n.collapsed + count_nodes(&n.children))
        .sum()
}

/// Replaces the children of every node `level` levels down with a count.
fn collapse_at(nodes: &mut [TreeNode], level: usize) {
    for n in nodes {
        if level == 0 {
            if !n.children.is_empty() {
                n.collapsed += count_nodes(&n.children);
                n.children.clear();
            }
        } else {
            collapse_at(&mut n.children, level - 1);
        }
    }
}

/// Collapses the deepest levels first until the tree fits in `max_tokens` (or only roots remain).
fn fit_tree(mut nodes: Vec<TreeNode>, max_tokens: usize) -> Vec<TreeNode> {
    let size = |n: &Vec<TreeNode>| serde_json::to_string(n).map(|s| s.len() / 4).unwrap_or(0);
    let mut depth = depth_of(&nodes);
    while depth > 1 && size(&nodes) > max_tokens {
        depth -= 1;
        collapse_at(&mut nodes, depth - 1);
    }
    nodes
}

/// The fix of an agent session's human claim over MCP (D-ME2C0): the CLI's names RDY_ACTOR.
pub(crate) const MCP_HUMAN_CLAIM_FIX: &str =
    "claim your own agent: actor, and relay the person's words with rdy_answer";

/// The checks of `rdy_session`'s arguments, in order, before anything changes: the role, the
/// view's form, the agent claim (D-ME2C0), the claim against the call's `_meta` and the
/// connection's (D-4PHYQ), and canon as a reader's view only (ses1). The session, its role and
/// its view. The projectless server ([`crate::bootstrap`]) runs the same checks.
pub(crate) fn checked_session(
    p: &SessionParams,
    bound: Option<&crate::claims::Key>,
    stated: Option<&crate::claims::Asked>,
) -> Result<(Session, Role, String), RdyError> {
    checked_session_with(p, bound, stated, crate::claims::mismatch)
}

/// [`checked_session`] whose claim disagreement is `mismatch`: an HTTP request binds no
/// connection, so its refusal is [`crate::claims::http_mismatch`].
pub(crate) fn checked_session_with(
    p: &SessionParams,
    bound: Option<&crate::claims::Key>,
    stated: Option<&crate::claims::Asked>,
    mismatch: fn() -> RdyError,
) -> Result<(Session, Role, String), RdyError> {
    let role = crate::claims::parse_role(&p.role)?;
    // D-CDC9J: the harness session's form, before anything changes
    if let Some(id) = &p.harness_session {
        rdy_engine::kungfu_session::check_harness_session(id)?;
    }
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
    Ok((session, role, view))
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
    let (session, role, view) =
        checked_session_with(&p, st.bound.as_ref(), st.claim.as_ref(), mismatch)?;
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
    Ok(out)
}

pub fn rdy_overview(st: &mut McpState, p: ScopeParams) -> Result<Value, RdyError> {
    check_tokens(p.max_tokens)?;
    let s = session(st)?;
    let st_ = st.engine.read();
    let scope = scope_of(&st.view, &st_, &p.scope)?;
    let position = st_.version_position(&scope)?;
    let max = p.max_tokens.unwrap_or(4000);
    // cc6 (FW-H7): coverage is for the current state only; at a past landing or in a proposal
    // version (ls8) the overview leaves it out, as briefings, search hits and fact sheets do
    let past = st_.coverage_left_out(&scope);
    // cc15 (FW-CH3a): the score, its dimensions, the issue count and the kinds, from the
    // memoised summary; the pages, areas and issues are `rdy_coverage`'s. A coverage read error
    // never fails the overview: `coverage_error` says why the coverage is left out.
    let (coverage, coverage_error) = if past {
        (None, None)
    } else {
        let cov_scope = st_.coverage_scope(&scope)?;
        match st_.coverage_summary(&cov_scope) {
            Ok(s) => (Some(json!(&*s)), None),
            Err(e) => (
                None,
                Some(json!(rdy_engine::coverage::coverage_error_text(&e))),
            ),
        }
    };
    // a carried removal this store does not repeat is part of the current store, whatever the
    // content scope: its serialized size is reserved first and no part of it is dropped
    let carried = st_.carried_warnings()?;
    let carried_json = (!carried.is_empty()).then(|| json!(carried));
    let carried_tokens = carried_json.as_ref().map_or(0, tokens_of);
    // the sync state of each remote and the uncovered-removal warnings (D-3RSCW, D-47HVF): local
    // facts of the current store, whole and outside the fit, as the carried warnings are
    let sync_json = super::sync_status(&st_)?;
    let uncovered = st_.uncovered_warnings()?;
    let uncovered_json = (!uncovered.is_empty()).then(|| json!(uncovered));
    let sync_tokens =
        sync_json.as_ref().map_or(0, tokens_of) + uncovered_json.as_ref().map_or(0, tokens_of);
    // a build warning this reply will carry is whole and outside the fit, as the carried ones
    let warning_tokens = st
        .build_warning_due
        .as_ref()
        .map_or(0, |w| tokens_of(w) + 4);
    // ain4: the reminder this reply carries, whole and outside the fit, as the warnings
    let reminder_tokens = if super::reminder_due(st, &s) {
        super::REMINDER_TOKENS
    } else {
        0
    };
    let daemon = st
        .engine
        .daemon_identity()
        .map(|(v, b)| format!("rdy {v} build {b}"));
    // MCP over HTTP: the setting, the endpoint while it serves, and what it does now (never the
    // token). Its serialized cost is reserved with the other fixed parts, against the effective
    // budget: the default counts when the call gives none.
    let mcp_http = st.engine.mcp_http().map(|h| h.to_json());
    let mcp_http_tokens = mcp_http.as_ref().map_or(0, tokens_of);
    if carried_tokens > 0 && carried_tokens + 300 > max {
        return Err(RdyError::new(
            E_REDACTION_BUDGET,
            REDACTION_BUDGET_MESSAGE,
            rdy_engine::carried_warning::CARRIED_WARNING_BUDGET_FIX,
        ));
    }
    // the tree gets what the fixed parts (coverage included) leave
    let reserve = 300
        + sync_tokens
        + carried_tokens
        + warning_tokens
        + reminder_tokens
        + daemon.as_ref().map_or(0, |d| d.len().div_ceil(4))
        + mcp_http_tokens
        + coverage.as_ref().map_or(0, tokens_of)
        + coverage_error.as_ref().map_or(0, tokens_of);
    let tree = fit_tree(st_.tree(&scope, None, None)?, max.saturating_sub(reserve));
    let views: Vec<Value> = st_
        .views_with_changes()
        .into_iter()
        .map(|(name, n)| json!({"name": name, "changes": n}))
        .collect();
    let landings = st_.landings()?.len();
    // ec10 (D-KQ4CA): the repo id, and the origin of a clone or a fork, as `rdy status` shows them
    let mut project = json!({"name": st_.project_name(), "description": st_.project_description()});
    if let Some(p) = project.as_object_mut() {
        p.extend(rdy_engine::repo::repo_json(&st_)?);
    }
    let mut out = json!({
        "pack": st_.pack().name, "daemon": daemon, "session": {"actor": s.actor, "view": st.view},
        "project": project,
        "canon": {"landings": landings},
        "open_report": open_report_json(&st.engine.open_report()),
        "views": views, "tree": tree, "version_position": position,
    });
    if let Some(h) = mcp_http {
        out["mcp_http"] = h;
    }
    if let Some(c) = coverage {
        out["coverage"] = c;
    }
    if let Some(e) = coverage_error {
        out["coverage_error"] = e;
    }
    // malt1: a session in a member view of an open set sees the set and its other members
    if let Some((stable, version, set)) = st_.alt_of_view(&st.view)? {
        let info = st_.alt_info(stable, version, &set)?;
        out["alternatives"] = json!({
            "set": info.id,
            "title": info.title,
            "question": info.question,
            "members": info.members.iter().map(|m| json!({
                "label": m.label, "view": m.view, "owner": m.owner,
                "changes": m.changes, "mine": m.view == st.view,
            })).collect::<Vec<_>>(),
        });
    }
    // repo links: the live links with their state and the pins behind; left out when the project
    // has none. A read error never fails the overview. rdy_links has the whole reading.
    if !past
        && let Ok(list) = st_.links()
        && (!list.links.is_empty() || !list.unlinked.is_empty())
    {
        out["links"] = json!({
            "links": list.links.iter().map(|l| json!({
                "alias": l.alias, "state": l.state, "pins_behind": l.pins_behind,
            })).collect::<Vec<_>>(),
            "unlinked": list.unlinked.len(),
        });
    }
    // the rest of the reply fits what the warnings leave; the warnings are added whole
    let mut out = budget(
        out,
        Some(max.saturating_sub(carried_tokens + sync_tokens + warning_tokens + reminder_tokens)),
    );
    if let Some(w) = carried_json {
        out["redaction_warnings"] = w;
    }
    if let Some(sync) = sync_json {
        out["sync"] = sync;
    }
    if let Some(w) = uncovered_json {
        out["uncovered_warnings"] = w;
    }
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
    let st_ = st.engine.read();
    let versions = st_.versions()?;
    let current = versions.last().map(|v| v.name.clone());
    Ok(json!({"versions": versions, "current": current}))
}
