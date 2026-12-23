//! `rdy_write`'s `markdown` op (D-1JVRB): a doc's edited Markdown read back into a tree of
//! anchored and new blocks.
//!
//! [`read_doc`] is pure. It takes the sent text, the pack, the stored doc and each decision's
//! derived status, and reads no file, store or network. It takes the text apart at the anchors
//! and end marks that the markdown read writes. An anchored block is read by the inverse of the
//! read's own form for its type; a block with no anchor is new, and the import mapping gives its
//! type. No block is ever matched by its text.
//!
//! [`compute_ops`] then turns the tree into the write's creates, updates, moves and deletes, and
//! the write path runs those in place of the op.
mod apply;
mod forms;
mod ops;
mod walk;

pub(crate) use apply::expand;
pub use apply::{CreatedBlock, MarkdownReport};
pub use ops::{DocOps, compute_ops, doc_ops};

use crate::error::{E_BAD_INPUT, E_LIMIT, RdyError};
use crate::markdown_import::UnmappedKind;
use crate::{Materialized, source_body};
use rdy_model::{Block, BlockId, FieldValue, tree};
use rdy_schema::Pack;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::tool_reads::markdown;

/// What the sent Markdown says about its doc.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocTree {
    /// The digest in the doc end mark: what the text was read from.
    pub digest: String,
    /// The doc's new title, when the title line changed.
    pub title: Option<String>,
    /// The doc's content blocks in text order; each block's parent comes before it.
    pub nodes: Vec<Node>,
    /// What the import mapping could not map in the new text, ordered by line and kind.
    pub unmapped: Vec<Row>,
    /// The doc's blocks whose anchor is still on a line that no marked block holds, so the text
    /// may not delete them: a content block's as the first thing on the line, a section's
    /// anywhere on it.
    pub still_anchored: BTreeSet<BlockId>,
}

/// One block of the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// The index in [`DocTree::nodes`] of its parent section; `None` for a child of the doc.
    pub parent: Option<usize>,
    pub block: NodeBlock,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeBlock {
    /// A stored block the text names by its anchor, and what the text changes of it.
    Anchored { id: BlockId, changes: Changes },
    /// A block with no anchor.
    New {
        block_type: &'static str,
        fields: BTreeMap<String, FieldValue>,
        body: String,
    },
}

/// What the text changes of an anchored block: only what it shows differently.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub set: BTreeMap<String, FieldValue>,
    pub unset: Vec<String>,
    pub body: Option<String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.set.is_empty() && self.unset.is_empty() && self.body.is_none()
    }
}

/// An `unmapped` row of the sent text: `line` is one-based in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Row {
    pub line: usize,
    pub kind: UnmappedKind,
}

/// The doc `doc` and every block under it, in the order the read gives them.
fn reading_order<'a>(m: &'a Materialized, doc: &BlockId) -> Vec<&'a Block> {
    let mut out = vec![];
    let mut stack: Vec<&Block> = m.get(doc).into_iter().collect();
    while let Some(b) = stack.pop() {
        out.push(b);
        stack.extend(m.children(Some(&b.id)).into_iter().rev());
    }
    out
}

/// One block's entry in the markdown read, without its end marks.
fn entry(m: &Materialized, b: &Block, statuses: &BTreeMap<BlockId, String>) -> String {
    if b.is_redacted() {
        return format!("`{}` {}", b.id, source_body(b));
    }
    let status = statuses.get(&b.id).map(String::as_str);
    markdown::block_markdown(b, m, markdown::doc_depth(m, b), status)
}

/// The whole doc `doc` as one page of the markdown read gives it, end marks included.
pub fn render_doc(
    pack: &Pack,
    m: &Materialized,
    doc: &BlockId,
    statuses: &BTreeMap<BlockId, String>,
) -> String {
    let order = reading_order(m, doc);
    let entries: Vec<String> = order
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let next = order.get(i + 1).copied();
            let mut e = entry(m, b, statuses);
            let marks = markdown::end_marks(m, b, &e, next);
            e.push_str(&marks);
            e.extend(markdown::doc_end_mark(m, pack, b, next));
            e
        })
        .collect();
    entries.join("\n\n")
}

fn refusal(message: impl Into<String>, fix: impl Into<String>) -> RdyError {
    RdyError::new(E_BAD_INPUT, message, fix)
}

/// The fix of a text that holds only part of a doc.
const READ_ONE_PAGE: &str = "read the whole doc in one page: call rdy_read with a larger max_tokens (the limit is 100000), then edit that text";

fn cut_refusal(id: &BlockId) -> RdyError {
    refusal(
        format!("the Markdown text holds a cut mark, `!{id}`: the read cut that block"),
        READ_ONE_PAGE,
    )
}

/// A bound of the shared block walk, said of a write.
fn write_limit(mut e: RdyError) -> RdyError {
    if e.code == E_LIMIT {
        e.message = e.message.replacen("Markdown import", "Markdown write", 1);
        e.fix = "split the doc into smaller docs".into();
    }
    e
}

/// A line that is an end mark or a cut mark.
#[derive(Debug)]
enum Mark {
    /// `` `/<id>` ``, or with `@<digest>` a doc's.
    End { id: BlockId, digest: Option<String> },
    /// `` `!<id>` ``.
    Cut(BlockId),
}

impl Mark {
    fn of(line: &str) -> Option<Mark> {
        let inner = line.trim_end().strip_prefix('`')?.strip_suffix('`')?;
        if let Some(id) = inner.strip_prefix('!') {
            return BlockId::parse(id).ok().map(Mark::Cut);
        }
        let target = inner.strip_prefix('/')?;
        let (id, digest) = match target.split_once('@') {
            Some((id, hex)) => {
                let hex_digit = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
                if hex.len() != 12 || !hex.bytes().all(hex_digit) {
                    return None;
                }
                (id, Some(hex.to_string()))
            }
            None => (target, None),
        };
        let id = BlockId::parse(id).ok()?;
        Some(Mark::End { id, digest })
    }
}

/// The digest of the doc end mark that ends `text` (LF line breaks) and the offset of its line.
fn end_of<'a>(doc: &BlockId, text: &'a str) -> Result<(String, &'a str), RdyError> {
    let trimmed = text.trim_end();
    let start = trimmed.rfind('\n').map_or(0, |i| i + 1);
    let after_blank = trimmed[..start]
        .strip_suffix('\n')
        .is_none_or(|head| head.rsplit('\n').next().unwrap_or("").trim().is_empty());
    match Mark::of(&trimmed[start..]) {
        Some(Mark::Cut(id)) => Err(cut_refusal(&id)),
        Some(Mark::End {
            id,
            digest: Some(digest),
        }) if id == *doc && after_blank => Ok((digest, &text[..start])),
        _ => Err(refusal(
            format!("the Markdown text does not end with the end mark of doc {doc}"),
            READ_ONE_PAGE,
        )),
    }
}

/// CR LF as LF.
fn lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// The digest in the doc end mark of `text`, checked before anything else is read from it.
/// Refuses a text that a cut mark ends, or that does not end with the end mark of `doc`.
pub fn sent_digest(doc: &BlockId, text: &str) -> Result<String, RdyError> {
    end_of(doc, &lf(text)).map(|(digest, _)| digest)
}

/// Reads `text`, an edit of the markdown read of the doc `doc` in `stored`, into a tree.
/// `statuses` holds each decision's derived status, as the read shows it.
///
/// Every refusal is `E_BAD_INPUT`, or `E_LIMIT` past a bound of the block walk, and names what
/// it refuses. The caller bounds the size of `text` and compares [`DocTree::digest`].
pub fn read_doc(
    pack: &Pack,
    stored: &Materialized,
    doc: &BlockId,
    statuses: &BTreeMap<BlockId, String>,
    text: &str,
) -> Result<DocTree, RdyError> {
    let doc_block = stored
        .get(doc)
        .filter(|b| b.block_type == tree::DOC)
        .ok_or_else(|| {
            refusal(
                format!("{doc} is not a doc"),
                "name a doc by its id or path",
            )
        })?;
    let order = reading_order(stored, doc);
    if let Some(s) = order
        .iter()
        .find(|b| b.block_type == "section" && !b.body.is_empty() && !b.is_redacted())
    {
        return Err(refusal(
            format!(
                "section {} has a body, which a markdown write cannot carry",
                s.id
            ),
            "change this doc with create, update, move and delete ops",
        ));
    }
    let text = lf(text);
    let (digest, body) = end_of(doc, &text)?;
    let (title_line, _) = body.split_once('\n').unwrap_or((body, ""));
    let title = title_line
        .trim_end()
        .strip_prefix("# ")
        .and_then(|t| t.strip_suffix(&format!("{{#{doc}}}")))
        .ok_or_else(|| {
            refusal(
                format!("the Markdown text does not start with the title line of doc {doc}"),
                format!("keep the first line of the read, `# <title> {{#{doc}}}`"),
            )
        })?;
    let title = title.strip_suffix(' ').unwrap_or(title).trim();
    let title =
        (title != doc_block.field_str("title").unwrap_or("").trim()).then(|| title.to_string());
    let walk = walk::Walk::new(pack, stored, statuses, doc_block, &order, body);
    let (nodes, unmapped, still_anchored) = walk.run(title_line.len())?;
    Ok(DocTree {
        digest,
        title,
        nodes,
        unmapped,
        still_anchored,
    })
}
