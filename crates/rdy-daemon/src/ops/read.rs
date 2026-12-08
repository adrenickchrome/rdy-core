//! The read ops: status, show, ls, log, impact, trace, suspects, tags and block.
use super::*;
use rdy_engine::config_levels::{ConfigSnapshot, config_warnings_snapshot};
use rdy_engine::engine::open_report_json;
use rdy_engine::show::ShowTarget;
use rdy_engine::{E_BAD_INPUT, HISTORY_MAX, RdyError, Scope};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LogArgs {
    limit: Option<usize>,
    since: Option<String>,
    /// Check every signature offline: each row adds `signatures` and `tag_signatures`.
    #[serde(default)]
    verify: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CoverageArgs {
    scope: Option<String>,
    path: Option<String>,
    max_tokens: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ShowArgs {
    id: String,
    scope: Option<String>,
    #[serde(default)]
    blame: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LsArgs {
    path: Option<String>,
    scope: Option<String>,
    depth: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ImpactArgs {
    id: String,
    depth: Option<u32>,
    scope: Option<String>,
}

/// `trace`'s arguments: the same closed keys as `rdy_trace` (D-1876T).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TraceArgs {
    id: String,
    scope: Option<String>,
    depth: Option<i64>,
    detail: Option<bool>,
    max_tokens: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScopeArgs {
    scope: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BlockArgs {
    id: String,
    view: Option<String>,
}

/// A decision's derived status in words, e.g. "superseded by D-3K0TY" or "live".
fn status_words(status: &Value) -> Option<String> {
    let word = status["status"].as_str()?.replace('_', " ");
    let list = |k: &str| -> Vec<String> {
        status[k]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    let (by, parts) = (list("by"), list("parts"));
    Some(match (by.is_empty(), parts.is_empty()) {
        (true, _) => word,
        (false, true) => format!("{word} by {}", by.join(", ")),
        (false, false) => format!("{word} by {} (parts: {})", by.join(", "), parts.join("; ")),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StatusArgs {
    /// Adds the byte report. It walks the log on the writer, so it waits for a write; a plain
    /// status stays a read of the published state.
    #[serde(default)]
    log_bytes: bool,
}

pub(super) fn status(cx: &OpContext, a: StatusArgs) -> Result<Value, RdyError> {
    // QA only. The memory checkpoint is taken with no reply alive: the report is built, which
    // fills the reads' memos, let go at the checkpoint, and built again for the answer from the
    // same state. A write that lands behind those reads moves the checkpoint, so all of it runs
    // again. Nothing is cleared between the attempts.
    #[cfg(feature = "qa-memory-census")]
    {
        const ATTEMPTS: u64 = 4;
        let mut attempt = 1;
        loop {
            let start = crate::shared::census::live_bytes(cx.engine)?;
            let report = status_report(cx, &a)?;
            // a reply with no memory report takes no checkpoint
            if report.get("memory").is_none() {
                return Ok(report);
            }
            let seq = report["seq"].clone();
            let mut memory = crate::shared::census::checkpoint(cx.engine, report)?;
            let mut v = status_report(cx, &a)?;
            let census = &mut memory["census"];
            let moved = census["moved"] == true || v["seq"] != seq;
            if moved && attempt < ATTEMPTS {
                attempt += 1;
                continue;
            }
            census["moved"] = json!(moved);
            census["checkpoint"]["attempts"] = json!(attempt);
            census["request_start_live_bytes"] = json!(start);
            v["memory"] = memory;
            return Ok(v);
        }
    }
    #[cfg(not(feature = "qa-memory-census"))]
    status_report(cx, &a)
}

fn status_report(cx: &OpContext, a: &StatusArgs) -> Result<Value, RdyError> {
    let st = cx.engine.read();
    // every part below reads the index in this one transaction: each transaction of its own was
    // another meeting with the writer's locks of the index
    let held = st.reader().hold_index_read()?;
    let landings = st.landings()?.len();
    let canon = st.version_position(&Scope::Canon)?;
    let mut warnings = vec![];
    let mut views = vec![];
    for name in st.view_names() {
        if name.contains(':') {
            warnings.push(format!(
                "view {name:?} has ':' in its name (reserved for scopes since addendum A): read it as view:{name}, propose it with --view view:{name}; it can't receive new writes"
            ));
        }
    }
    for (name, changes) in st.views_with_changes() {
        let pos = st.version_position(&Scope::View(name.clone()))?;
        let owner = st.view_head(&name).and_then(|h| h.owner.as_ref());
        views.push(
            json!({"name": name, "changes": changes, "owner": owner, "version_position": pos}),
        );
    }
    // each settings file is read once (the user config, `.rdy.yaml` and the local file): the
    // config and pack warnings, MCP over HTTP's setting and the hub floors below take them from
    // this one read
    let root = cx.engine.root();
    let config = ConfigSnapshot::read_for_env(&root);
    for w in config_warnings_snapshot(&config) {
        warnings.push(format!("{}: {}; {}", w.code, w.message, w.fix));
    }
    // a carried removal this store does not repeat is a warning while a span still holds its
    // payload (D-QF2HQ): the string joins the list, the structured form is `redaction_warnings`
    let carried = st.carried_warnings()?;
    for w in &carried {
        warnings.push(format!("{}: {}; {}", w.code, w.message, w.fix));
    }
    // a local change that holds removed content no removal covers repeats on every read
    // (D-FNRXT, D-47HVF): `sync_redaction` is the only provider of these warnings
    let uncovered = st.uncovered_warnings()?;
    for w in &uncovered {
        warnings.push(format!("{}: {}; {}", w.code, w.message, w.fix));
    }
    // a history still arriving (D-GGTYA): its progress, said once after the others. A key file
    // missing or damaged never fails the status: its error is the corruption warning, and the
    // progress counts only what it can prove
    let history = match st.history_status()? {
        Some((p, damage)) => {
            if let Some(e) = damage {
                warnings.push(format!("{}: {}; {}", e.code, e.message, e.fix));
            }
            if !p.complete {
                let w = p.warning();
                warnings.push(format!("{}: {}; {}", w.code, w.message, w.fix));
            }
            Some(p)
        }
        None => None,
    };
    let suspects = st.suspect_details(&Scope::Canon)?.len();
    // cc15 (FW-CH3a): the current score, its dimensions, the issue count and the kinds, from
    // the memoised summary; the pages, areas and issues are `rdy coverage`'s. A coverage read
    // error never fails the status: `coverage_error` says why the coverage is left out.
    let (coverage, coverage_error) = match st.coverage_summary(&Scope::Canon) {
        Ok(s) => (Some(to_json(&*s)), None),
        Err(e) => (None, Some(rdy_engine::coverage::coverage_error_text(&e))),
    };
    let mut v = json!({
        "pack": st.pack().name,
        "daemon": cx.engine.daemon_identity().map(|(v, b)| format!("rdy {v} build {b}")),
        "landings": landings,
        "suspects": suspects,
        "version_position": canon,
        "views": views,
        "warnings": warnings,
        "seq": st.seq(),
        "open_report": open_report_json(&cx.engine.open_report()),
        "quarantine": quarantine(&cx.engine.root()),
    });
    if let Some(p) = history {
        v["history"] = to_json(&p);
    }
    // MCP over HTTP: the setting, the endpoint while it serves, and what it does now; never the
    // token. Left out of a run with no daemon.
    if let Some(h) = cx.engine.mcp_http_snapshot(&config) {
        v["mcp_http"] = h.to_json();
    }
    // ec10 (D-DAGNB): the repo id, and the origin of a clone or a fork
    if let Some(o) = v.as_object_mut() {
        o.extend(rdy_engine::repo::repo_json(&st)?);
    }
    // repo links: the live links with their state and the pins behind, left out when the project
    // has none. A read error never fails the status; `rdy links` has the whole reading.
    if let Ok(list) = st.links()
        && (!list.links.is_empty() || !list.unlinked.is_empty())
    {
        v["links"] = json!({
            "links": list.links.iter().map(|l| {
                let mut row = json!({
                    "alias": l.alias, "state": l.state, "pins_behind": l.pins_behind,
                });
                if let Some(last) = &l.last {
                    row["tag"] = json!(last.tag);
                    if let Some(at) = &last.delivered_at {
                        row["delivered_at"] = json!(at);
                    }
                }
                row
            }).collect::<Vec<_>>(),
            "unlinked": list.unlinked.len(),
        });
    }
    if let Some(c) = coverage {
        v["coverage"] = c;
    }
    if let Some(e) = coverage_error {
        v["coverage_error"] = Value::String(e);
    }
    if !carried.is_empty() {
        v["redaction_warnings"] = to_json(&carried);
    }
    // D-3RSCW: each remote's sync state; left out when no remote has any
    if let Some(sync) = rdy_mcp::tools::sync_status(&st)? {
        v["sync"] = sync;
    }
    if !uncovered.is_empty() {
        v["uncovered_warnings"] = to_json(&uncovered);
    }
    // D-EJ93S: each share remote's recorded floor and the features above it; no record, no member
    let floors = rdy_engine::hub_floor::status_rows_snapshot(&st, &config);
    if !floors.is_empty() {
        v["hub_floors"] = to_json(&floors);
    }
    // D-CRXNA: each upgrade backup beside the store, with its size; none, no member
    if let Some(b) = rdy_engine::maintenance::backups_json(&cx.engine.root()) {
        v["upgrade_backups"] = b;
    }
    // D-Y18E1: the local kungfu miss counts, one line and the retained rows; nothing when zero
    {
        use rdy_engine::kungfu_counts as kc;
        let rows = kc::status_rows(&cx.engine.root().join(".rdy"));
        let today = kc::Day::today();
        if let Some(line) = kc::summary_line(&kc::summarize(&rows, today)) {
            v["kungfu"] = Value::String(line);
            v["kungfu_counts"] = Value::Array(kc::rows_json(&rows, today));
        }
    }
    // the byte report reads on the writer, past the parts that share the transaction
    drop(held);
    // the byte report: one serialized census, so no write lands inside it (D-4YRQ4)
    if a.log_bytes {
        let bytes = cx.engine.read_serialized(Box::new(|r| {
            let mut v = json!({});
            super::project::add_log_bytes(&mut v, r)?;
            Ok(v)
        }))?;
        if let (Some(into), Value::Object(from)) = (v.as_object_mut(), bytes) {
            into.extend(from);
        }
        // the daemon's memory report (deep-gate soak): the allocator's live bytes (Linux with
        // glibc, else null) and the bytes the capped caches say they hold. A run with no daemon
        // has no long-lived process to report on, so it leaves it out.
        if cx.engine.daemon_identity().is_some() {
            #[cfg(not(feature = "qa-memory-census"))]
            {
                v["memory"] = memory_report(st.reader());
            }
            // QA only: `status` puts the same numbers and the owner census here, from a
            // checkpoint it takes once this report is built
            #[cfg(feature = "qa-memory-census")]
            {
                v["memory"] = Value::Null;
            }
        }
    }
    Ok(v)
}

/// The daemon's memory report: the allocator's live bytes (Linux with glibc, else null) and the
/// bytes the store's capped caches say they hold, the landing-map cache and the index
/// database's page cache together (`StoreReader::capped_cache_bytes`).
#[cfg(any(test, not(feature = "qa-memory-census")))]
fn memory_report(reader: &rdy_store::StoreReader) -> Value {
    json!({
        "live_bytes": crate::sys::malloc_live_bytes(),
        "capped_cache_bytes": reader.capped_cache_bytes(),
    })
}

pub(super) fn show(cx: &OpContext, a: ShowArgs) -> Result<Value, RdyError> {
    let st = cx.engine.read();
    // pshow1, dq7: `P-<id>@<n>`, a proposal version's hash or a landing (O13). Scope does not
    // apply to either. Anything else is a block.
    match st.show_target(&a.id)? {
        ShowTarget::Proposal(id) => {
            if a.blame {
                return Err(RdyError::new(
                    E_BAD_INPUT,
                    "blame applies to blocks, not proposals",
                    "drop --blame to read the proposal version, or pass a block id",
                ));
            }
            return Ok(json!({"proposal": to_json(&st.proposal_show(&id)?)}));
        }
        ShowTarget::Landing(id) => {
            if a.blame {
                return Err(RdyError::new(
                    E_BAD_INPUT,
                    "blame applies to blocks, not landings",
                    "drop --blame to read the landing, or pass a block id",
                ));
            }
            return Ok(to_json(&st.landing_show(&id, None, None)?));
        }
        ShowTarget::Block => {}
    }
    // repo links: `<alias>:<id>` is a block cited from a linked project. It has no local history
    // and no scope of its own to blame: the read is its text, read-only, with its provenance.
    if rdy_model::reference::foreign_ref(a.id.trim()).is_some() {
        if a.blame {
            return Err(RdyError::new(
                E_BAD_INPUT,
                "blame applies to blocks of this project, not to cited blocks",
                "drop --blame to read the cited block",
            ));
        }
        let read = rdy_engine::tool_reads::read_entries(
            &st,
            &a.id,
            &cx.session.default_view(),
            &a.scope,
            // yaml carries every field and the body; compact would give only a one-line summary
            "yaml",
            None,
        )?;
        return Ok(json!({
            "id": a.id.trim(),
            "cited": true,
            "read_only": true,
            "text": read.entries.join(read.sep),
        }));
    }
    // D-FP6Y1: `<id>@<content hash>` is the stored block alone, with no scope and no history to
    // blame; an exact tag name and every other pin go on to the tag read below
    if rdy_engine::tool_reads::content_pin(&st, &a.id)?.is_some() && a.blame {
        return Err(RdyError::new(
            E_BAD_INPUT,
            "blame needs a scoped block, not a content-hash pin",
            "drop --blame to read the pinned content",
        ));
    }
    if let Some(sc) =
        rdy_engine::tool_reads::resolve_stored_content(&st, &a.id, a.scope.as_deref())?
    {
        return Ok(rdy_engine::tool_reads::stored_content_show(&sc));
    }
    // refv1: `id@version` or a ref line reads under that version; a clashing scope is refused
    let target = rdy_model::reference::parse_target(&a.id)
        .map_err(|m| RdyError::new(E_BAD_INPUT, m, rdy_model::reference::BAD_REF_FIX))?;
    let text = target
        .scope_text(a.scope.as_deref())
        .map_err(|m| RdyError::new(E_BAD_INPUT, m, rdy_model::reference::PIN_CLASH_FIX))?;
    let scope = scope_of(&st, cx, text.as_deref())?;
    let bid = st.resolve_id(&scope, &target.id)?;
    let ctx = st.context(&scope, &bid)?;
    let mut v = to_json(&ctx);
    let words = status_words(&v["status"]);
    v["status_words"] = words.map_or(Value::Null, Value::String);
    if let Some(conflict) = st.conflict_info(&scope, &bid)? {
        v["conflict"] = to_json(&conflict);
    }
    // cgr1: inflight is an analysis scope with no history; its context carries `inflight`
    // instead. `--blame` there still asks history, which names the scopes it reads.
    if scope == Scope::Inflight && !a.blame {
        return Ok(v);
    }
    // blame1: the last change (or, with `blame`, every version) with its author, landing and why
    let h = st.history(&scope, &bid, if a.blame { HISTORY_MAX } else { 1 })?;
    v["justification"] = h
        .entries
        .first()
        .map_or(Value::Null, |e| to_json(&e.justification));
    v["history"] = to_json(&h.entries);
    v["history_more"] = Value::Bool(h.more);
    // a history still arriving leaves out the entries behind its frontier: the context's
    // warnings say so once, after its as-built warnings
    Ok(v)
}

pub(super) fn ls(cx: &OpContext, a: LsArgs) -> Result<Value, RdyError> {
    let st = cx.engine.read();
    let scope = scope_of(&st, cx, a.scope.as_deref())?;
    Ok(to_json(&st.tree(&scope, a.path.as_deref(), a.depth)?))
}

/// `log`; with `verify`, each row with its signature reports, checked offline with the
/// configured trust file, parsed once (no agent is asked).
pub(super) fn log(cx: &OpContext, a: LogArgs) -> Result<Value, RdyError> {
    if a.verify {
        let trust = rdy_engine::signing_read::configured_trust(&cx.engine.root())?;
        let st = cx.engine.read();
        return rdy_engine::signing_read::verified_log(
            &st,
            a.since.as_deref(),
            a.limit,
            trust.as_ref(),
        );
    }
    let st = cx.engine.read();
    let rows = to_json(&st.log_page(a.since.as_deref(), a.limit)?);
    // the log stops at an incomplete history's frontier and says so once: the rows go under
    // `items` beside the warning
    Ok(match st.history_warning()? {
        Some(w) => json!({
            "items": rows,
            "warnings": [{"code": w.code, "message": w.message, "fix": w.fix}],
        }),
        None => rows,
    })
}

pub(super) fn impact(cx: &OpContext, a: ImpactArgs) -> Result<Value, RdyError> {
    let st = cx.engine.read();
    let scope = scope_of(&st, cx, a.scope.as_deref())?;
    let bid = st.resolve_id(&scope, &a.id)?;
    let items = st.impact(&scope, &bid, a.depth.unwrap_or(3))?;
    let mut v = json!({"items": items});
    let by_area = rdy_engine::by_area(&items);
    if !by_area.is_empty() {
        v["by_area"] = json!(by_area);
    }
    Ok(v)
}

/// Why a block says what it says (D-1876T): the reply `rdy_trace` returns, over the canon scope
/// by default as every read op reads. The token limit, the depth range, the pinned version and
/// the root's refusal are the tool's.
pub(super) fn trace(cx: &OpContext, a: TraceArgs) -> Result<Value, RdyError> {
    let options = rdy_mcp::tools::trace_options(a.depth, a.detail, a.max_tokens)?;
    let st = cx.engine.read();
    // refv1: `id@version` or a ref line reads under that version; a clashing scope is refused
    let target = rdy_model::reference::parse_target(&a.id)
        .map_err(|m| RdyError::new(E_BAD_INPUT, m, rdy_model::reference::BAD_REF_FIX))?;
    let text = target
        .scope_text(a.scope.as_deref())
        .map_err(|m| RdyError::new(E_BAD_INPUT, m, rdy_model::reference::PIN_CLASH_FIX))?;
    let scope = scope_of(&st, cx, text.as_deref())?;
    let bid = st
        .resolve_id(&scope, &target.id)
        .map_err(rdy_mcp::tools::trace_root_error)?;
    Ok(to_json(&st.trace(&scope, &bid, options)?))
}

pub(super) fn suspects(cx: &OpContext, a: ScopeArgs) -> Result<Value, RdyError> {
    let st = cx.engine.read();
    let scope = scope_of(&st, cx, a.scope.as_deref())?;
    Ok(json!({"items": st.suspect_details(&scope)?}))
}

/// The coverage report of a scope (default canon) or a path, cut to `max_tokens` as the MCP
/// tool cuts it. A read: nothing is written.
pub(super) fn coverage(cx: &OpContext, a: CoverageArgs) -> Result<Value, RdyError> {
    check_max_tokens(a.max_tokens)?;
    let st = cx.engine.read();
    let scope = scope_of(&st, cx, a.scope.as_deref())?;
    rdy_mcp::tools::coverage_reply(&st, &scope, a.path.as_deref(), a.max_tokens)
}

pub(super) fn tags(cx: &OpContext) -> Result<Value, RdyError> {
    let st = cx.engine.read();
    let versions = st.versions()?;
    let current = versions.last().map(|v| v.name.clone());
    Ok(json!({"versions": versions, "current": current}))
}

pub(super) fn block(cx: &OpContext, a: BlockArgs) -> Result<Value, RdyError> {
    let st = cx.engine.read();
    let view = view_of(cx.session, a.view);
    let scope = Scope::View(view);
    let bid = st.resolve_id(&scope, &a.id)?;
    let b = st.block(&scope, &bid)?;
    // msw8: the conflict the view reads the block under, which `rdy edit` sends back with the
    // version, so a conflict that changed while the editor was open is refused
    let conflict = st.conflict_on(&scope, &bid)?.map(|c| c.id.to_string());
    Ok(json!({
        "id": b.id.to_string(),
        "version": b.version_hash().to_string(),
        "conflict": conflict,
        "yaml": st.block_yaml(&scope, &b)?,
    }))
}

#[cfg(test)]
mod tests {
    /// r6913: the memory report's capped caches count the index database's page cache beside
    /// the landing-map cache: a store's first writes leave pages in the index cache, and the
    /// report says so.
    #[test]
    fn r6913_memory_report_counts_the_index_cache() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = rdy_store::Store::create(&dir.path().join("s")).unwrap();
        for i in 0..4 {
            s.put_blob(format!("blob {i}").as_bytes()).unwrap();
        }
        let r = s.reader();
        let index = r.index_cache_bytes();
        assert!(index > 0, "the writes' pages are cached");
        let v = super::memory_report(&r);
        assert_eq!(
            v["capped_cache_bytes"].as_u64(),
            Some((r.map_cache_bytes() + index) as u64),
            "{v}"
        );
    }
}
