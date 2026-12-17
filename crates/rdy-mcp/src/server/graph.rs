//! The `graph` family's tool registration.

use crate::params::Parameters;
use crate::server::RdyServer;
use crate::tools::{self, ContextParams, DiffParams, IdParams, SuspectsParams, TraceParams};
use rmcp::{model::CallToolResult, tool, tool_router};

#[tool_router(router = graph_router, vis = "pub(crate)")]
impl RdyServer {
    #[tool(
        description = "By id or path: everything about one block: fields, body, version (use as base for updates), doc, links in and out, decision status, governing decisions, suspects. With ids (up to 100) or path (a folder or doc, in tree order) each block's context comes without its history, a missing id as its own error and a cut said by truncated and omitted. Also the block's history (newest 20 versions: change, author, the importer of an imported change, justification, landing and approver) and the justification of the change that last wrote it. history_more says the block has older versions than those 20; truncated and omitted say max_tokens cut entries from the reply. `id` may be `id@version` or a ref line `[id@version] …`, read under that version. Governing decisions include live decisions that affect an entity the block describes."
    )]
    async fn rdy_context(&self, Parameters(p): Parameters<ContextParams>) -> CallToolResult {
        self.run("rdy_context", p, tools::rdy_context).await
    }

    #[tool(
        description = "By id or path: blast radius: blocks that depend on the given block through references or dependency links (depends_on, conditional_on, implements, decided_by, describes, affects, reflects), by depth. Decisions that refine or supersede it are listed at depth 1 and not followed. Each item's via says which edge reached it: via.kind (references or a link name) to via.from."
    )]
    async fn rdy_impact(&self, Parameters(p): Parameters<IdParams>) -> CallToolResult {
        self.run("rdy_impact", p, tools::rdy_impact).await
    }

    #[tool(
        description = "Why a block says what it says: governing decisions, sources, lineage, one-step premises, questions, introduction and acceptance landings, and sealed plans. depth is 1 to 8, default 3. detail adds recorded evidence. max_tokens defaults to 1000. Continue at an id in frontier."
    )]
    async fn rdy_trace(&self, Parameters(p): Parameters<TraceParams>) -> CallToolResult {
        self.run("rdy_trace", p, tools::rdy_trace).await
    }

    #[tool(
        description = "Compare two scopes block by block, older to newer. With only from, rdy supplies the other side: a view diffs from its base landing, tag: or landing: diffs to canon, canon diffs from its previous landing, and proposal:P-x@n diffs from the version's base. inflight needs both sides. doc limits both sides to one doc or folder; a block that moved in or out shows as added or removed, with moved naming the other side; the blocks under it show as added or removed without moved. Compact by default: ids, paths, change kinds, summaries and changed field names. detail: true adds field values and word-level body diffs. max_tokens defaults to 4000. A cut drops body pieces first, then field values, then entries from the end; counts are never cut, omitted counts what left, and next, passed as page, reads the rest. rdy_schema's diff documents the shape."
    )]
    async fn rdy_diff(&self, Parameters(p): Parameters<DiffParams>) -> CallToolResult {
        self.run("rdy_diff", p, tools::rdy_diff).await
    }

    #[tool(
        description = "References and premises (depends_on, conditional_on, implements, decided_by, reflects) whose target changed or was deleted since the block pinned it, or links of any kind to a decision that was superseded or revoked. After checking a \"changed\" suspect, clear it with a repin op in rdy_write. Returns items and total. max_tokens defaults to 4000; a cut result drops items from the end and carries next: pass it as page with the same scope until next is absent."
    )]
    async fn rdy_suspects(&self, Parameters(p): Parameters<SuspectsParams>) -> CallToolResult {
        self.run("rdy_suspects", p, tools::rdy_suspects).await
    }
}
