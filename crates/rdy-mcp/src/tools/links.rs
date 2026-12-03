//! `rdy_links`: the repo links of the project and what they deliver (repo links, D-DAPR8). It
//! reads canon and the foreign copy and writes nothing; the engine's `tool_reads::links_reply`
//! builds the reply over `links`, `link_show` and `link_refs`, and the CLI's `rdy links` reads
//! the same.

use super::*;
use rdy_engine::tool_reads::{LinksInput, links_reply};
use rdy_engine::*;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

pub use rdy_engine::tool_reads::LINKS_OPS;

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LinksParams {
    /// list (default): every repo link with its state, and the delivered repos no link names. show: what the link `alias` delivers and the instructions it has not adopted; needs alias. refs: the pins of canon to cited content, by repo; alias limits it to that link's repo.
    pub op: Option<String>,
    /// The alias of a repo link. Required by show; optional with refs; refused with list.
    pub alias: Option<String>,
}

/// `rdy_links`: the links, one link's delivery, or the pins to cited content.
pub fn rdy_links(st: &mut McpState, p: LinksParams) -> Result<Value, RdyError> {
    session(st)?;
    let input = LinksInput {
        op: p.op.as_deref(),
        alias: p.alias.as_deref(),
    };
    links_reply(&st.engine.read(), &None, &input)
}
