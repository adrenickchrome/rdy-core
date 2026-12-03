//! rdy_context, rdy_impact, rdy_suspects and rdy_trace: one block's neighbourhood and its why.

use super::*;
use rdy_engine::tool_reads::{TraceInput, trace_reply};
use rdy_engine::*;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

/// How many versions `rdy_context` carries of a block's history.
pub const CONTEXT_HISTORY: usize = 20;

pub fn rdy_context(st: &mut McpState, p: IdParams) -> Result<Value, RdyError> {
    check_tokens(p.max_tokens)?;
    session(st)?;
    let st_ = st.engine.read();
    // repo links: `<alias>:<id>` is a block cited from a linked project. It has no local
    // neighbourhood or history: the context is its read-only text with its provenance.
    if rdy_model::reference::foreign_ref(p.id.trim()).is_some() {
        let read =
            rdy_engine::tool_reads::read_entries(&st_, &p.id, &st.view, &p.scope, "compact", None)?;
        let v = json!({
            "id": p.id.trim(),
            "cited": true,
            "read_only": true,
            "text": read.entries.join(read.sep),
        });
        return Ok(budget(v, p.max_tokens));
    }
    let (scope, id) = read_target(&st.view, &st_, &p.id, &p.scope)?;
    let ctx = st_.context(&scope, &id)?;
    let mut v = serde_json::to_value(ctx).expect("context json");
    if let Some(c) = st_.conflict_info(&scope, &id)? {
        v["conflict"] = json!(c);
    }
    // cgr1: inflight is an analysis scope with no history; its context carries `inflight` instead
    if scope != Scope::Inflight {
        let h = st_.history(&scope, &id, CONTEXT_HISTORY)?;
        v["justification"] = json!(h.entries.first().and_then(|e| e.justification.clone()));
        v["history_more"] = json!(h.more);
        v["history"] = json!(h.entries);
    }
    Ok(budget(v, p.max_tokens))
}

pub fn rdy_impact(st: &mut McpState, p: IdParams) -> Result<Value, RdyError> {
    check_tokens(p.max_tokens)?;
    session(st)?;
    let st_ = st.engine.read();
    let scope = scope_of(&st.view, &st_, &p.scope)?;
    let id = st_.resolve_id(&scope, &p.id)?;
    let items = st_.impact(&scope, &id, p.depth.unwrap_or(3))?;
    let mut v = json!({"items": items});
    let by_area = rdy_engine::by_area(&items);
    if !by_area.is_empty() {
        v["by_area"] = json!(by_area);
    }
    Ok(budget(v, p.max_tokens))
}

/// What `rdy_suspects` takes (D-T0GXT). The engine owns the token cut, so the reply is not budgeted again.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuspectsParams {
    /// "canon", a view name (an existing view, or your session's), "tag:<version>", "landing:<id>", "proposal:P-<id>@<n>" or "view:<name>". Defaults to the session view.
    pub scope: Option<String>,
    /// The budget of the reply, at most 100000 (default 4000).
    pub max_tokens: Option<usize>,
    /// next from the previous page, with the same scope.
    pub page: Option<String>,
}

/// `rdy_suspects` (D-T0GXT): `{items, total, next?}`: every suspect when they fit the budget, else
/// the page of whole rows that fits, with `next` while rows remain.
pub fn rdy_suspects(st: &mut McpState, p: SuspectsParams) -> Result<Value, RdyError> {
    check_tokens(p.max_tokens)?;
    session(st)?;
    let st_ = st.engine.read();
    let scope = scope_of(&st.view, &st_, &p.scope)?;
    let scope_text = p.scope.clone().unwrap_or_else(|| st.view.clone());
    st_.suspects_page(
        &scope,
        &scope_text,
        p.page.as_deref(),
        p.max_tokens
            .unwrap_or(rdy_engine::suspect_reply::SUSPECTS_DEFAULT_TOKENS),
    )
}

/// What `rdy_trace` takes (D-1876T). It takes no page, cursor, mutation, output-file or
/// timestamp: a trace is one bounded read of one captured scope.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TraceParams {
    /// A block id or a path. Also `id@version` or a whole ref line `[id@version] …`, read under that version.
    pub id: String,
    /// "canon", a view name (an existing view, or your session's), "tag:<version>", "landing:<id>", "proposal:P-<id>@<n>" or "view:<name>". Defaults to the session view.
    pub scope: Option<String>,
    /// How many steps of lineage to walk, 1 to 8 (default 3). A value outside that range is refused, a negative one too.
    pub depth: Option<i64>,
    /// Add the recorded evidence: authored options, sealed plans, landing evidence and the whole re-affirmation record.
    pub detail: Option<bool>,
    /// The budget of the reply, at most 100000 (default 1000). A cut drops whole decision rows, deepest first, and names each in frontier.
    pub max_tokens: Option<usize>,
}

pub use rdy_engine::tool_reads::{TRACE_UNKNOWN_FIX, trace_options, trace_root_error};

/// `rdy_trace`: why a block says what it says, from the recorded decisions and landings of one
/// scope (D-1876T). The engine owns the token cut: the reply is not budgeted again.
pub fn rdy_trace(st: &mut McpState, p: TraceParams) -> Result<Value, RdyError> {
    check_tokens(p.max_tokens)?;
    session(st)?;
    let input = TraceInput {
        id: &p.id,
        depth: p.depth,
        detail: p.detail,
        max_tokens: p.max_tokens,
    };
    trace_reply(&st.engine.read(), &st.view, &p.scope, &input)
}
