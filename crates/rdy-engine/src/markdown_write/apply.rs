//! The `markdown` op in the write path: the op becomes its computed ops on the write's starting
//! view, ahead of the checks of an ordinary write, and the reply says what they did.
use super::{DocOps, Row, doc_ops, reading_order, refusal, sent_digest};
use crate::brief::BriefRegistry;
use crate::error::{E_LIMIT, E_STALE_BASE, RdyError};
use crate::tool_reads::markdown::doc_digest;
use crate::{MAX_OPS_PER_WRITE, Materialized, ReadState, Scope};
use rdy_model::{BlockId, decision, tree};
use rdy_schema::Pack;
use serde::Serialize;
use std::collections::BTreeMap;

/// `rdy_write`'s reply for a `markdown` op. Each list is in doc order, and a block that is
/// edited and moved is in both.
#[derive(Clone, Debug, Serialize)]
pub struct MarkdownReport {
    pub doc: String,
    pub creates: Vec<CreatedBlock>,
    pub updates: Vec<String>,
    pub moves: Vec<String>,
    pub deletes: Vec<String>,
    /// What the import mapping could not map in the new text.
    pub unmapped: Vec<Row>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CreatedBlock {
    pub id: String,
    #[serde(rename = "type")]
    pub block_type: &'static str,
}

impl DocOps {
    /// The reply for these ops on `doc`; `created` maps each `$` name to the id its write gave.
    pub(crate) fn report(
        self,
        doc: &BlockId,
        created: &BTreeMap<String, String>,
    ) -> MarkdownReport {
        let ids = |ids: Vec<BlockId>| ids.iter().map(ToString::to_string).collect();
        MarkdownReport {
            doc: doc.to_string(),
            creates: self
                .creates
                .into_iter()
                .filter_map(|(name, block_type)| {
                    let id = created.get(&name)?.clone();
                    Some(CreatedBlock { id, block_type })
                })
                .collect(),
            updates: ids(self.updates),
            moves: ids(self.moves),
            deletes: ids(self.deletes),
            unmapped: self.unmapped,
        }
    }
}

/// The doc that `id` names and the ops of `text` against it, on the view `m` materializes.
///
/// A cited block is read-only, and `id` is judged as written. The text must end with the doc's
/// end mark, and the mark's digest must be the view's, so that the text never deletes or
/// overwrites what another write made after the read. The ops are then computed and bounded, and
/// a text that changes nothing is refused. The write then judges the ops, and the briefing
/// `brief`, which must cover the doc, as it judges any write's.
#[allow(clippy::too_many_arguments)]
pub(crate) fn expand(
    pack: &Pack,
    st: &ReadState,
    scope: &Scope,
    m: &Materialized,
    briefs: &BriefRegistry,
    brief: Option<&str>,
    id: &str,
    text: &str,
) -> Result<(BlockId, DocOps), RdyError> {
    crate::foreign_guard::Guard::new(st, m).check(id)?;
    let doc = st.resolve_id(scope, id)?;
    let Some(block) = m.get(&doc).filter(|b| b.block_type == tree::DOC) else {
        return Err(refusal(
            format!("{id} is not a doc"),
            "name a doc by its id or path",
        ));
    };
    // ahead of the text: an older text may name blocks that are gone
    if sent_digest(&doc, text)? != doc_digest(m, pack, block) {
        // a current briefing of the doc comes first, so that its refusal gives the token of one;
        // that token is no answer to the digest. A current text's briefing is judged once, with
        // the computed ops.
        crate::brief::check(
            pack,
            briefs,
            m,
            || st.graph(scope),
            &[],
            &crate::reaffirm::Selection::default(),
            brief,
            Some(&doc),
        )?;
        return Err(RdyError::new(
            E_STALE_BASE,
            format!("doc {doc} is not as it was when this text was read"),
            "read the doc again with rdy_read in markdown format, and make the edit in that text",
        ));
    }
    // each decision's derived status, as the read shows it
    let graph = st.graph(scope)?;
    let statuses: BTreeMap<BlockId, String> = reading_order(m, &doc)
        .into_iter()
        .filter(|b| b.block_type == decision::DECISION)
        .filter_map(|b| {
            let status = serde_json::to_value(graph.status(&b.id)?).ok()?;
            Some((b.id.clone(), status["status"].as_str()?.to_string()))
        })
        .collect();
    let plan = doc_ops(pack, m, &doc, &statuses, text)?;
    if plan.ops.len() > MAX_OPS_PER_WRITE {
        return Err(RdyError::new(
            E_LIMIT,
            format!(
                "{} ops in one write; the limit is {MAX_OPS_PER_WRITE}",
                plan.ops.len()
            ),
            "change fewer blocks in one write, then read the doc again",
        ));
    }
    if plan.ops.is_empty() {
        return Err(refusal(
            format!("the markdown text changes nothing in doc {doc}"),
            "send the read with your edit in it; this op never moves a decision, a question or another supporting block, so use a move op for that",
        ));
    }
    Ok((doc, plan))
}
