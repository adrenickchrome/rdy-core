//! The token budget: counting, cutting text and fitting a reply into `max_tokens`.

pub use rdy_engine::tool_reads::budget;
pub(super) use rdy_engine::tool_reads::tokens_of;

/// The budget of an MCP read that names none (D-S033V). A read tool applies it at the MCP
/// boundary, to a first call and to a continuation alike. The engine's own default, the CLI's,
/// the briefing's and the consequences' stay as they are.
pub const READ_DEFAULT_TOKENS: usize = 1000;

/// The budget an MCP read runs with: the caller's `max_tokens`, else [`READ_DEFAULT_TOKENS`].
pub fn read_tokens(max_tokens: Option<usize>) -> usize {
    max_tokens.unwrap_or(READ_DEFAULT_TOKENS)
}
