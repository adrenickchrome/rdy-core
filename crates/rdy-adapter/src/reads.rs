//! The read and search replies for a host that embeds rdy core (D-7V6NJ, TASK-1613).
//!
//! [`Snapshot::read`] and [`Snapshot::search`] return the JSON body that `rdy_read` and
//! `rdy_search` return for the same parameters on the same state, because both call one builder
//! (`rdy_engine::tool_reads`). They omit the transport `reminder`. The adapter has no session, so
//! three inputs that belong to one are refused with `E_BAD_INPUT`: a view name as `scope`, `page`
//! and `brief: true`. The scopes it accepts are `canon`, `tag:<version>`, `landing:<id>` and
//! `proposal:P-<id>@<n>`; none is a default but `canon`. A full landing hash (`landing:` and 64
//! lowercase hex) reads any landing that D-Y32MN's reach finds from the snapshot's captured
//! refs: canon, a tag, a held chain or a replaced mark, and a met landing's `rebased_from`. A
//! shorter landing id matches among canon's chain, as `rdy_read` matches it. In a holder,
//! `view:<name>@<op>` (the op's 64 lowercase hex digits) reads a pushed view at that op of the
//! chain of its captured head, with the base and the included set at that op (D-00ZG2); a
//! project keeps refusing every view scope, because its views have owners and sessions. A cut
//! reply carries `truncated` and `omitted` and no `next`: a host narrows the read instead of
//! paging it.
//!
//! [`Snapshot::overview`], [`Snapshot::query`], [`Snapshot::read_tags`] and [`Snapshot::log`] do
//! the same for `rdy_overview`, `rdy_query`, `rdy_tags` and `rdy_log`. Their scope is `canon`
//! (the default), `tag:<version>` or `landing:<id>`: a view and a proposal version are refused
//! with `E_BAD_INPUT`, and a store with no canon, as a holder that took only tags, needs a tag
//! or a landing. `page` is refused. `read_tags` gives the snapshot's versions at every scope.
//! `log` lists the chain that ends at the scope's landing, newest first, and its `since` and
//! `landing` name landings of that chain; it refuses `verify: true`, because the trust file is a
//! project's. An overview here has no `session`, `open_report`, `mcp_http`, `upgrade_backups`,
//! `kungfu` or `alternatives`, which describe a session or the process that serves one, and its
//! `daemon` is null. A cut query has fewer `matches` than `total`.
//!
//! [`Snapshot::links`], [`Snapshot::trace`] and [`Snapshot::brief`] do the same for `rdy_links`,
//! `rdy_trace` and `rdy_brief`, with those scopes and the same refusals. `links` reads the
//! `repo_link` blocks of the scope's state, beside what the store's foreign log holds now.
//! `trace` takes an id that pins a version, which reads under that version. `brief` registers
//! nothing: its reply has no token and no cursor, and a cut briefing is narrowed, not paged.

use crate::store::Snapshot;
use rdy_engine::search::{SearchFilters, SearchQuery};
use rdy_engine::tool_reads::{
    self, BriefInput, LinksInput, LogInput, OverviewHost, QueryInput, TraceInput, check_tokens,
};
use rdy_engine::{E_BAD_INPUT, E_NOT_FOUND, RdyError, ReadState, Scope, is_proposal_ref};
use rdy_model::Hash;
use rdy_store::StoreError;
use rdy_store::holder::StoreMode;
use rdy_store::view::ViewHead;
use serde::Deserialize;
use serde_json::{Value, json};

/// The scope `rdy_read` and `rdy_search` take when none is given.
const DEFAULT_SCOPE: &str = "canon";

/// What `rdy_read` takes, less the session's `page`, which is refused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadRequest {
    /// A block id, key or path; `<doc>#<heading-slug>`; `id@version`; or `P-<id>@<n>` for a
    /// proposal version.
    pub id: String,
    /// `canon` (the default), `tag:<version>`, `landing:<id>` or `proposal:P-<id>@<n>`; in a
    /// holder also `view:<name>@<op>`.
    pub scope: Option<String>,
    /// `compact` (the default), `markdown` or `yaml`.
    pub format: Option<String>,
    /// Keep only the blocks whose text matches: a substring, or `/regex/`.
    pub pattern: Option<String>,
    pub max_tokens: Option<usize>,
    /// Refused: a cursor belongs to a session.
    pub page: Option<String>,
}

/// What `rdy_search` takes, less the session's `page` and `brief`, which are refused.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchRequest {
    pub query: String,
    pub regex: bool,
    pub ignore_case: bool,
    /// `canon` (the default), `tag:<version>`, `landing:<id>` or `proposal:P-<id>@<n>`; in a
    /// holder also `view:<name>@<op>`.
    pub scope: Option<String>,
    pub max_tokens: Option<usize>,
    pub filters: SearchFilters,
    /// Refused: a cursor belongs to a session.
    pub page: Option<String>,
    /// Refused: a briefing token belongs to a session.
    pub brief: bool,
}

/// What `rdy_overview` takes. `page` is refused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverviewRequest {
    /// `canon` (the default), `tag:<version>` or `landing:<id>`.
    pub scope: Option<String>,
    pub max_tokens: Option<usize>,
    /// Refused: a cursor belongs to a session.
    pub page: Option<String>,
}

/// What `rdy_query` takes, less the session's `page`, which is refused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryRequest {
    /// The filter expression.
    pub filter: String,
    /// `canon` (the default), `tag:<version>` or `landing:<id>`.
    pub scope: Option<String>,
    pub max_tokens: Option<usize>,
    /// Refused: a cursor belongs to a session.
    pub page: Option<String>,
}

/// What [`Snapshot::read_tags`] takes: a scope, which is checked and changes nothing. `page` is
/// refused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TagsRequest {
    /// `canon` (the default), `tag:<version>` or `landing:<id>`.
    pub scope: Option<String>,
    /// Refused: a cursor belongs to a session.
    pub page: Option<String>,
}

/// What `rdy_log` takes and a scope, less the session's `page`, which is refused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogRequest {
    /// `canon` (the default), `tag:<version>` or `landing:<id>`: the log ends at its landing.
    pub scope: Option<String>,
    /// At most this many landings, newest first.
    pub limit: Option<usize>,
    /// Only landings after this one: a landing id, `landing:<id>` or `tag:<version>`.
    pub since: Option<String>,
    pub max_tokens: Option<usize>,
    /// `true` is refused: the trust file is a project's.
    pub verify: Option<bool>,
    /// A landing id, `landing:<id>` or `tag:<version>`: that landing's row and its change list.
    pub landing: Option<String>,
    /// Refused: a cursor belongs to a session.
    pub page: Option<String>,
}

/// What `rdy_links` takes and a scope. `page` is refused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinksRequest {
    /// `list` (the default), `show` or `refs`.
    pub op: Option<String>,
    /// The alias of a repo link: required by `show`, optional with `refs`, refused with `list`.
    pub alias: Option<String>,
    /// `canon` (the default), `tag:<version>` or `landing:<id>`.
    pub scope: Option<String>,
    /// Refused: a cursor belongs to a session.
    pub page: Option<String>,
}

/// What `rdy_trace` takes. `page` is refused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceRequest {
    /// A block id or a path; also `id@version` or a whole ref line, read under that version.
    pub id: String,
    /// `canon` (the default), `tag:<version>` or `landing:<id>`.
    pub scope: Option<String>,
    /// How many steps of lineage to walk, 1 to 8 (default 3).
    pub depth: Option<i64>,
    /// Add the recorded evidence.
    pub detail: Option<bool>,
    pub max_tokens: Option<usize>,
    /// Refused: a cursor belongs to a session.
    pub page: Option<String>,
}

/// What `rdy_brief` takes, less the session's `page`, which is refused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BriefRequest {
    /// Block ids, keys or paths; `<doc>#<heading-slug>` covers that section.
    pub ids: Option<Vec<String>>,
    /// A doc or folder path, or `<doc>#<heading-slug>`: every block under it.
    pub path: Option<String>,
    /// A file in a code repo the project links. Not with `ids` or `path`.
    pub code_path: Option<String>,
    /// `canon` (the default), `tag:<version>` or `landing:<id>`.
    pub scope: Option<String>,
    pub max_tokens: Option<usize>,
    /// Refused: a cursor belongs to a session.
    pub page: Option<String>,
}

fn refuse(what: String, fix: &str) -> RdyError {
    RdyError::new(E_BAD_INPUT, what, fix)
}

/// The scope text a host may name; a view name, `view:<name>` and `inflight` belong to a session.
/// A holder's pushed view at an op (`view:<name>@<op>`) belongs to none: `holder` says whether
/// the store is one.
fn check_scope(
    scope: &Option<String>,
    holder: impl FnOnce() -> Result<bool, RdyError>,
) -> Result<(), RdyError> {
    let Some(text) = scope else {
        return Ok(());
    };
    let ok = text == DEFAULT_SCOPE
        || ["tag:", "landing:", "proposal:"]
            .iter()
            .any(|p| text.starts_with(p))
        || (view_op(scope).is_some() && holder()?);
    if ok {
        return Ok(());
    }
    Err(refuse(
        view_scope(text),
        "use canon, tag:<version>, landing:<id> or proposal:P-<id>@<n>",
    ))
}

/// The message of a scope text that names a view.
fn view_scope(text: &str) -> String {
    format!("scope {text:?} names a view: a view belongs to a session")
}

/// The landing a `landing:<64 lowercase hex>` scope names; None for every other scope text.
fn full_landing(scope: &Option<String>) -> Option<Hash> {
    // a hash parses from exactly 64 lowercase hex digits
    scope.as_deref()?.strip_prefix("landing:")?.parse().ok()
}

/// The view and the op a `view:<name>@<64 lowercase hex>` scope names; None for every other
/// scope text.
fn view_op(scope: &Option<String>) -> Option<(&str, Hash)> {
    view_op_of(scope.as_deref()?)
}

/// The view and the op that the scope text `text` names as `view:<name>@<64 lowercase hex>`.
pub(crate) fn view_op_of(text: &str) -> Option<(&str, Hash)> {
    let (name, op) = text.strip_prefix("view:")?.rsplit_once('@')?;
    // a hash parses from exactly 64 lowercase hex digits
    Some((name, op.parse().ok()?))
}

fn check_page(page: &Option<String>) -> Result<(), RdyError> {
    if page.is_some() {
        return Err(refuse(
            "page continues a read of a session: the adapter has none".into(),
            "omit page, and narrow the call with pattern, #section, filters or max_tokens",
        ));
    }
    Ok(())
}

/// A reply without its cursor: the adapter keeps no read to continue.
fn without_next(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.remove("next");
    }
    v
}

/// `E_NOT_FOUND`: a full landing hash that D-Y32MN's reach does not find from the captured refs.
pub(crate) fn unreached(hash: Hash) -> RdyError {
    RdyError::new(
        E_NOT_FOUND,
        format!("landing {hash} is not reached from canon, a tag, a held chain or a replaced mark"),
        "name a landing this store reaches, or read canon",
    )
}

/// `E_NOT_FOUND`: an op that the chain of view `name`'s captured head does not hold.
fn no_view_op(name: &str, op: Hash) -> RdyError {
    RdyError::new(
        E_NOT_FOUND,
        format!("view {name:?} has no op {op} in its chain"),
        "name a head op of this view; read its heads with view_heads",
    )
}

/// What a read of a scope text reads: the engine's resolution of the text, a scope the snapshot
/// resolved, or a pushed view's own state at an op, read as that view.
enum Target {
    Engine,
    At(Scope),
    View(Box<ReadState>, Scope),
}

/// A scope text resolved for a read: the scope, and for a holder's pushed view at an op the
/// view's own state, which the scope reads instead of the snapshot's state.
pub(crate) struct Resolved {
    pub(crate) view: Option<Box<ReadState>>,
    pub(crate) scope: Scope,
}

impl Snapshot {
    /// Whether the snapshot's store is a holder.
    pub(crate) fn is_holder(&self) -> Result<bool, RdyError> {
        Ok(self.read_state().reader().mode()? == StoreMode::Holder)
    }

    /// The state of pushed view `name` at `op` (D-00ZG2): `op` must lie in the chain of the
    /// view's captured head, so a later push is never reached; else `E_NOT_FOUND`.
    fn view_state(&self, name: &str, op: Hash) -> Result<ReadState, RdyError> {
        let read = self.read_state();
        read.ensure_current_epoch()?;
        let head = self.view_head_at_op(name, op)?;
        let state = read.pushed_view_state(name, head)?;
        read.ensure_current_epoch()?;
        Ok(state)
    }

    /// The head of pushed view `name` at `op`, an op of the chain of the view's captured head;
    /// else `E_NOT_FOUND`.
    pub(crate) fn view_head_at_op(&self, name: &str, op: Hash) -> Result<ViewHead, RdyError> {
        let Some(captured) = self.captured_views().get(name) else {
            return Err(no_view_op(name, op));
        };
        match self
            .read_state()
            .reader()
            .view_head_at(name, &captured.head, &op)
        {
            Ok(head) => Ok(head),
            Err(StoreError::NotFound(x)) if x == op => Err(no_view_op(name, op)),
            Err(e) => Err(e.into()),
        }
    }

    /// What a read of `scope` reads (see [`Target`]). The scope text has passed `check_scope`.
    fn target(&self, scope: &Option<String>) -> Result<Target, RdyError> {
        if let Some(s) = self.reached_scope(scope)? {
            return Ok(Target::At(s));
        }
        if let Some((name, op)) = view_op(scope) {
            let state = self.view_state(name, op)?;
            return Ok(Target::View(Box::new(state), Scope::View(name.to_string())));
        }
        Ok(Target::Engine)
    }

    /// The one scope resolver of the adapter's reads: `check_scope`, then a full landing hash
    /// (D-Y32MN's reach), then a holder's pushed view at an op (D-00ZG2), then the engine's
    /// resolution of the text (`tool_reads::scope_of`). None is `canon`. `search` and the
    /// compare calls take every scope through it; `read` takes its first three steps and leaves
    /// the last to the engine, because a read's id may pin a version.
    pub(crate) fn read_scope(&self, text: Option<&str>) -> Result<Resolved, RdyError> {
        let scope = text.map(str::to_string);
        check_scope(&scope, || self.is_holder())?;
        Ok(match self.target(&scope)? {
            Target::At(scope) => Resolved { view: None, scope },
            Target::View(view, scope) => Resolved {
                view: Some(view),
                scope,
            },
            Target::Engine => Resolved {
                view: None,
                scope: tool_reads::scope_of(DEFAULT_SCOPE, self.read_state(), &scope)?,
            },
        })
    }

    /// The scope of a full landing hash: `Scope::At` the landing when D-Y32MN's reach finds it
    /// from the captured refs, else `E_NOT_FOUND`. None for every other scope text, which the
    /// engine resolves as it does for `rdy_read`.
    fn reached_scope(&self, scope: &Option<String>) -> Result<Option<Scope>, RdyError> {
        let Some(hash) = full_landing(scope) else {
            return Ok(None);
        };
        if self.reached_landing(hash)? {
            return Ok(Some(Scope::At(hash)));
        }
        Err(unreached(hash))
    }

    /// The scope of an overview, query, tags, log, links, trace or brief read: `canon` (the default), `tag:<version>`
    /// or `landing:<id>`, a full landing hash by D-Y32MN's reach; every other text is
    /// `E_BAD_INPUT`. Canon is the engine's to give or refuse, so a store with a canon reads it
    /// and one without needs a tag or a landing.
    fn landed_scope(&self, scope: &Option<String>) -> Result<Scope, RdyError> {
        const FIX: &str = "use canon, tag:<version> or landing:<id>";
        let text = scope.as_deref().unwrap_or(DEFAULT_SCOPE);
        if text.starts_with("proposal:") {
            return Err(refuse(
                format!("scope {text:?} names a proposal version: this read takes landed states"),
                FIX,
            ));
        }
        if !(text == DEFAULT_SCOPE || text.starts_with("tag:") || text.starts_with("landing:")) {
            return Err(refuse(view_scope(text), FIX));
        }
        match self.reached_scope(scope)? {
            Some(scope) => Ok(scope),
            None => self.read_state().resolve_scope(text),
        }
    }

    /// The reply `rdy_overview` gives for `req` on this snapshot, without `reminder` and the
    /// members of a session or a process (see the module docs).
    pub fn overview(&self, req: OverviewRequest) -> Result<Value, RdyError> {
        check_tokens(req.max_tokens)?;
        check_page(&req.page)?;
        let scope = self.landed_scope(&req.scope)?;
        tool_reads::overview_reply_at(
            self.read_state(),
            &scope,
            req.max_tokens,
            &OverviewHost::default(),
        )
    }

    /// The reply `rdy_query` gives for `req` on this snapshot, without `reminder` and `next`.
    pub fn query(&self, req: QueryRequest) -> Result<Value, RdyError> {
        check_tokens(req.max_tokens)?;
        check_page(&req.page)?;
        let scope = self.landed_scope(&req.scope)?;
        let paged = tool_reads::query_reply_at(
            self.read_state(),
            &scope,
            req.scope.as_deref().unwrap_or(DEFAULT_SCOPE),
            &QueryInput {
                filter: &req.filter,
                page: None,
                max_tokens: req.max_tokens,
            },
        )?;
        Ok(paged.reply)
    }

    /// The reply `rdy_tags` gives on this snapshot, without `reminder`: the same at every scope.
    /// [`Snapshot::tags`] gives the captured tag records instead.
    pub fn read_tags(&self, req: TagsRequest) -> Result<Value, RdyError> {
        check_page(&req.page)?;
        self.landed_scope(&req.scope)?;
        tool_reads::tags_reply(self.read_state(), &None)
    }

    /// The reply `rdy_log` gives for `req` on this snapshot, on the chain that ends at the
    /// scope's landing, without `reminder` and the cursor of one landing's change list.
    pub fn log(&self, req: LogRequest) -> Result<Value, RdyError> {
        check_tokens(req.max_tokens)?;
        check_page(&req.page)?;
        let scope = self.landed_scope(&req.scope)?;
        let paged = tool_reads::log_reply_at(
            self.read_state(),
            &scope,
            &LogInput {
                since: req.since.as_deref(),
                limit: req.limit,
                max_tokens: req.max_tokens,
                landing: req.landing.as_deref(),
                page: None,
                verify: req.verify == Some(true),
            },
        )?;
        Ok(paged.reply)
    }

    /// The reply `rdy_links` gives for `req` on this snapshot, read on the scope's state,
    /// without `reminder`.
    pub fn links(&self, req: LinksRequest) -> Result<Value, RdyError> {
        check_page(&req.page)?;
        let scope = self.landed_scope(&req.scope)?;
        tool_reads::links_reply_at(
            self.read_state(),
            &scope,
            &LinksInput {
                op: req.op.as_deref(),
                alias: req.alias.as_deref(),
            },
        )
    }

    /// The reply `rdy_trace` gives for `req` on this snapshot, without `reminder`.
    pub fn trace(&self, req: TraceRequest) -> Result<Value, RdyError> {
        let input = TraceInput {
            id: &req.id,
            depth: req.depth,
            detail: req.detail,
            max_tokens: req.max_tokens,
        };
        let options = tool_reads::trace_options(input.depth, input.detail, input.max_tokens)?;
        check_page(&req.page)?;
        // an id that pins a version names the scope
        let (target, pinned) = tool_reads::pinned_target(input.id, &req.scope)?;
        let scope = self.landed_scope(&pinned)?;
        let state = self.read_state();
        let id = state
            .resolve_id(&scope, &target)
            .map_err(tool_reads::trace_root_error)?;
        tool_reads::trace_reply_at(state, &scope, &id, options)
    }

    /// The reply `rdy_brief` gives for `req` on this snapshot, without `reminder`, the briefing
    /// token and the cursor: nothing is registered.
    pub fn brief(&self, req: BriefRequest) -> Result<Value, RdyError> {
        check_tokens(req.max_tokens)?;
        check_page(&req.page)?;
        let scope = self.landed_scope(&req.scope)?;
        tool_reads::brief_reply_at(
            self.read_state(),
            &scope,
            &BriefInput {
                ids: req.ids.as_deref(),
                path: req.path.as_deref(),
                code_path: req.code_path.as_deref(),
                page: None,
                max_tokens: req.max_tokens,
            },
            None,
        )
    }

    /// The reply `rdy_read` gives for `req` on this snapshot, without `reminder` and `next`.
    pub fn read(&self, req: ReadRequest) -> Result<Value, RdyError> {
        check_tokens(req.max_tokens)?;
        check_page(&req.page)?;
        check_scope(&req.scope, || self.is_holder())?;
        let state = self.read_state();
        if is_proposal_ref(&req.id) {
            if req.pattern.is_some() {
                return Err(refuse(
                    "pattern filters block reads, not a proposal version".into(),
                    "omit pattern",
                ));
            }
            return tool_reads::read_proposal(
                state,
                &req.id,
                req.format.as_deref(),
                req.max_tokens,
            );
        }
        let format = req.format.clone().unwrap_or_else(|| "compact".into());
        let read = match self.target(&req.scope)? {
            Target::At(scope) => tool_reads::read_entries_at(
                state,
                &req.id,
                &scope,
                &format,
                req.pattern.as_deref(),
            )?,
            Target::View(view, scope) => {
                let read = tool_reads::read_entries_at(
                    &view,
                    &req.id,
                    &scope,
                    &format,
                    req.pattern.as_deref(),
                )?;
                state.ensure_current_epoch()?;
                read
            }
            Target::Engine => tool_reads::read_entries(
                state,
                &req.id,
                DEFAULT_SCOPE,
                &req.scope,
                &format,
                req.pattern.as_deref(),
            )?,
        };
        // the token only names a cursor, and the adapter returns none; its length is the one a
        // cursor has, so the page is cut where `rdy_read` cuts it
        let token = read.token(&json!({"id": req.id, "scope": req.scope, "format": format}));
        Ok(without_next(tool_reads::read_page(
            &read,
            &token,
            0,
            req.max_tokens,
        )))
    }

    /// The reply `rdy_search` gives for `req` on this snapshot, without `reminder` and `next`.
    pub fn search(&self, req: SearchRequest) -> Result<Value, RdyError> {
        check_tokens(req.max_tokens)?;
        check_page(&req.page)?;
        if req.brief {
            return Err(refuse(
                "brief registers a briefing token with a session: the adapter has none".into(),
                "omit brief",
            ));
        }
        let state = self.read_state();
        let Resolved { view, scope } = self.read_scope(req.scope.as_deref())?;
        let reply = tool_reads::search_reply(
            view.as_deref().unwrap_or(state),
            &scope,
            &SearchQuery {
                text: req.query,
                regex: req.regex,
                ignore_case: req.ignore_case,
                filters: req.filters,
            },
            None,
            req.max_tokens,
            None,
        )?;
        if view.is_some() {
            state.ensure_current_epoch()?;
        }
        Ok(without_next(reply))
    }
}
