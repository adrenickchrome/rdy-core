//! rdy_query: the blocks a filter selects (D-HZYK0).

use super::*;
use rdy_engine::query_rows::QueryInput as QuerySource;
use rdy_engine::tool_reads::{Paged, QueryInput, query_reply};
use rdy_engine::*;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

/// What `rdy_query` takes. The engine owns the token cut, so the reply is not budgeted again.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueryParams {
    /// The filter expression; rdy_schema's filter gives the grammar. Pass exactly one of filter and query.
    pub filter: Option<String>,
    /// A filter, then stages after a lone |; rdy_schema's query gives the grammar. Pass exactly one of filter and query.
    pub query: Option<String>,
    /// "canon", a view name, "view:<name>", "tag:<version>", "landing:<id>", "proposal:P-<id>@<n>" or "inflight". Defaults to the session view.
    pub scope: Option<String>,
    /// The budget of the reply, at most 100000 (default 4000).
    pub max_tokens: Option<usize>,
    /// next from the previous page, with the same filter or query and scope.
    pub page: Option<String>,
}

/// `rdy_query`: the page of matches that fits the budget, in the scope's reading order.
pub fn rdy_query(st: &mut McpState, p: QueryParams) -> Result<Value, RdyError> {
    check_tokens(p.max_tokens)?;
    session(st)?;
    let source = QuerySource::from_options(p.filter.as_deref(), p.query.as_deref())?;
    let st_ = st.engine.read();
    let Paged { mut reply, next } = match source {
        QuerySource::Filter(filter) => query_reply(
            &st_,
            &st.view,
            &p.scope,
            &QueryInput {
                filter,
                page: p.page.as_deref(),
                max_tokens: p.max_tokens,
            },
        )?,
        QuerySource::Query(query) => {
            let scope = rdy_engine::tool_reads::scope_of(&st.view, &st_, &p.scope)?;
            let mut reply = st_.query_rows_page(
                &scope,
                p.scope.as_deref().unwrap_or(&st.view),
                query,
                p.page.as_deref(),
                p.max_tokens.unwrap_or(4000),
            )?;
            let next = reply.next.take();
            Paged {
                reply: serde_json::to_value(reply).expect("query rows json"),
                next,
            }
        }
    };
    if let Some(next) = next {
        reply["next"] = Value::String(next);
    }
    Ok(reply)
}
