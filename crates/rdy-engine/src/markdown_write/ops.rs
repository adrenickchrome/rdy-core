//! The ops of a markdown write: a [`DocTree`] against the stored doc, by anchor alone. A block
//! the tree does not name is deleted, so nothing is computed from a doc whose own read does not
//! give it back ([`check_reads_back`]). No block gets two ops and none is matched by its text.
use super::{DocTree, Node, NodeBlock, Row, read_doc, reading_order, refusal, render_doc};
use crate::Materialized;
use crate::error::RdyError;
use crate::query::field_json;
use crate::write::{MoveTo, OpInput};
use rdy_model::{Block, BlockId, FieldValue, Op, tree};
use rdy_schema::{Pack, TypeClass};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The ops a markdown write computes, and what they do, for its reply.
#[derive(Clone, Debug)]
pub struct DocOps {
    /// The doc's title, then each create, update and move in text order, so that a parent and a
    /// sibling come before the ops that name them; then the deletes, children first.
    pub ops: Vec<OpInput>,
    /// Each new block's `$` name in its create op and its type, in text order.
    pub creates: Vec<(String, &'static str)>,
    /// The blocks whose content changes, in text order; the doc first when its title does.
    pub updates: Vec<BlockId>,
    /// The blocks that move, in text order. A block that also changes has one update op.
    pub moves: Vec<BlockId>,
    /// The deleted blocks, in the stored doc's reading order.
    pub deletes: Vec<BlockId>,
    /// What the import mapping could not map in the new text.
    pub unmapped: Vec<Row>,
}

/// Reads `text`, an edit of the markdown read of the doc `doc`, and computes its ops
/// ([`compute_ops`]). The caller bounds the size of `text`, compares its digest first
/// ([`super::sent_digest`]) and bounds the number of ops. A doc that does not read back is
/// refused as such, whatever its text then reads as.
pub fn doc_ops(
    pack: &Pack,
    stored: &Materialized,
    doc: &BlockId,
    statuses: &BTreeMap<BlockId, String>,
    text: &str,
) -> Result<DocOps, RdyError> {
    match read_doc(pack, stored, doc, statuses, text) {
        Ok(tree) => compute_ops(pack, stored, doc, statuses, &tree),
        Err(e) => {
            if stored.get(doc).is_some_and(|b| b.block_type == tree::DOC) {
                check_reads_back(pack, stored, doc, statuses)?;
            }
            Err(e)
        }
    }
}

/// The ops that turn the stored doc `doc` into `tree`, which [`read_doc`] read for it. A doc
/// that the markdown read does not give back unchanged is refused first.
///
/// - A content block that the tree does not name is deleted, unless its anchor is still in the
///   text ([`DocTree::still_anchored`]): then the text is refused.
/// - A block with no anchor is created, under the `$md<n>` name of its place in the tree.
/// - Among the children of one parent, the blocks that stay are the longest run already in
///   order; of two such runs, the one that keeps the earlier blocks of the text. Every other
///   block of that parent moves.
/// - A supporting block is never created, changed, moved or deleted, and a deleted block that
///   still holds one is refused.
pub fn compute_ops(
    pack: &Pack,
    stored: &Materialized,
    doc: &BlockId,
    statuses: &BTreeMap<BlockId, String>,
    tree: &DocTree,
) -> Result<DocOps, RdyError> {
    check_reads_back(pack, stored, doc, statuses)?;
    let supporting = |b: &Block| pack.class_of(&b.block_type) == TypeClass::Supporting;
    let kept: BTreeSet<&BlockId> = tree
        .nodes
        .iter()
        .filter_map(|n| match &n.block {
            NodeBlock::Anchored { id, .. } => Some(id),
            NodeBlock::New { .. } => None,
        })
        .collect();
    let deleted: Vec<&Block> = reading_order(stored, doc)
        .into_iter()
        .skip(1)
        .filter(|b| !supporting(b) && !kept.contains(&b.id))
        .collect();
    if let Some(b) = deleted.iter().find(|b| tree.still_anchored.contains(&b.id)) {
        return Err(refusal(
            format!(
                "the text would delete {}, but its anchor is still in the text",
                b.id
            ),
            "to keep the block, put its anchor back at the start of its block, and look before it for an unclosed code fence or comment or a lost blank line; to delete it, take its anchor out too",
        ));
    }
    for b in &deleted {
        if let Some(held) = stored
            .children(Some(&b.id))
            .into_iter()
            .find(|c| supporting(c))
        {
            return Err(refusal(
                format!(
                    "{} {} is deleted, and it still holds {} ({}), a supporting block",
                    b.block_type, b.id, held.id, held.block_type
                ),
                format!(
                    "keep the anchor of {}, or first move {} out of it with a move op",
                    b.id, held.id
                ),
            ));
        }
    }

    // each node's name in an op: its id, or the `$` name its create defines
    let names: Vec<String> = tree
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| match &n.block {
            NodeBlock::Anchored { id, .. } => id.to_string(),
            NodeBlock::New { .. } => format!("$md{i}"),
        })
        .collect();
    let places = places(pack, stored, doc, &tree.nodes);

    let mut out = DocOps {
        ops: vec![],
        creates: vec![],
        updates: vec![],
        moves: vec![],
        deletes: deleted.iter().map(|b| b.id.clone()).collect(),
        unmapped: tree.unmapped.clone(),
    };
    if let Some(title) = &tree.title {
        out.updates.push(doc.clone());
        out.ops.push(OpInput::Update {
            id: doc.to_string(),
            base: None,
            fields: BTreeMap::from([("title".to_string(), title.as_str().into())]),
            unset: vec![],
            body: None,
            links: None,
            block_type: None,
            move_to: None,
        });
    }
    for (i, node) in tree.nodes.iter().enumerate() {
        let parent = Some(match node.parent {
            Some(p) => names[p].clone(),
            None => doc.to_string(),
        });
        // where a new or moved block goes: behind the block before it, or else ahead of one
        // that stays; with neither, it is appended
        let (after, before) = match places[i] {
            Place::Stays => (None, None),
            Place::After(a) => (Some(names[a].clone()), None),
            Place::Before(b) => (None, Some(names[b].clone())),
            Place::Append => (None, None),
        };
        let moved = places[i] != Place::Stays;
        match &node.block {
            NodeBlock::New {
                block_type,
                fields,
                body,
            } => {
                out.creates.push((names[i].clone(), block_type));
                out.ops.push(OpInput::Create {
                    block_type: block_type.to_string(),
                    id: Some(names[i].clone()),
                    parent,
                    after,
                    before,
                    fields: json_fields(fields),
                    body: body.clone(),
                    links: BTreeMap::new(),
                });
            }
            NodeBlock::Anchored { id, changes } => {
                if moved {
                    out.moves.push(id.clone());
                }
                if !changes.is_empty() {
                    out.updates.push(id.clone());
                    out.ops.push(OpInput::Update {
                        id: id.to_string(),
                        base: None,
                        fields: json_fields(&changes.set),
                        unset: changes.unset.clone(),
                        body: changes.body.clone(),
                        links: None,
                        block_type: None,
                        move_to: moved.then_some(MoveTo {
                            parent,
                            after,
                            before,
                        }),
                    });
                } else if moved {
                    out.ops.push(OpInput::Move {
                        id: id.to_string(),
                        base: None,
                        parent,
                        after,
                        before,
                    });
                }
            }
        }
    }
    // reading order puts a parent before its children, so the reverse deletes children first
    out.ops
        .extend(deleted.iter().rev().map(|b| OpInput::Delete {
            id: b.id.to_string(),
            base: None,
        }));
    Ok(out)
}

fn json_fields(fields: &BTreeMap<String, FieldValue>) -> BTreeMap<String, serde_json::Value> {
    fields
        .iter()
        .map(|(k, v)| (k.clone(), field_json(v)))
        .collect()
}

/// Where a node of the tree goes. The index is of another node under the same parent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// It is where it was, or it is a supporting block, which never moves.
    Stays,
    After(usize),
    Before(usize),
    Append,
}

/// The place of each node.
fn places(pack: &Pack, stored: &Materialized, doc: &BlockId, nodes: &[Node]) -> Vec<Place> {
    let mut out = vec![Place::Stays; nodes.len()];
    let mut siblings: BTreeMap<Option<usize>, Vec<usize>> = BTreeMap::new();
    for (i, n) in nodes.iter().enumerate() {
        siblings.entry(n.parent).or_default().push(i);
    }
    for (parent, sibs) in siblings {
        // the stored parent they share; a new section has none yet
        let parent = match parent.map(|p| &nodes[p].block) {
            None => Some(doc),
            Some(NodeBlock::Anchored { id, .. }) => Some(id),
            Some(NodeBlock::New { .. }) => None,
        };
        let position: HashMap<&BlockId, usize> = parent
            .map(|p| stored.children(Some(p)))
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(at, b)| (&b.id, at))
            .collect();
        // each sibling's stored position under this parent, and whether it is supporting
        let held: Vec<(Option<usize>, bool)> = sibs
            .iter()
            .map(|&i| match &nodes[i].block {
                NodeBlock::Anchored { id, .. } => (
                    position.get(id).copied(),
                    stored
                        .get(id)
                        .is_some_and(|b| pack.class_of(&b.block_type) == TypeClass::Supporting),
                ),
                NodeBlock::New { .. } => (None, false),
            })
            .collect();
        let candidates: Vec<(usize, usize)> = held
            .iter()
            .enumerate()
            .filter_map(|(k, &(at, supporting))| at.filter(|_| !supporting).map(|at| (k, at)))
            .collect();
        let mut stays = vec![false; sibs.len()];
        let order: Vec<usize> = candidates.iter().map(|&(_, at)| at).collect();
        for c in longest_increasing(&order) {
            stays[candidates[c].0] = true;
        }
        // a supporting block is a place to put a block beside only where the text has it where
        // it is: between the blocks that stay around it
        let mut next_stay = vec![usize::MAX; sibs.len()];
        let mut next = usize::MAX;
        for k in (0..sibs.len()).rev() {
            next_stay[k] = next;
            if stays[k] {
                next = held[k].0.unwrap_or(next);
            }
        }
        let mut fixed = stays.clone();
        let mut last = None;
        for k in 0..sibs.len() {
            let (at, supporting) = held[k];
            if supporting
                && let Some(at) = at
                && last.is_none_or(|l| at > l)
                && at < next_stay[k]
            {
                fixed[k] = true;
            }
            if fixed[k] {
                last = at;
            }
        }
        let mut next_fixed = vec![None; sibs.len()];
        let mut next = None;
        for k in (0..sibs.len()).rev() {
            next_fixed[k] = next;
            if fixed[k] {
                next = Some(sibs[k]);
            }
        }
        // the block before in the text that is already where it goes
        let mut before_it = None;
        for k in 0..sibs.len() {
            let (_, supporting) = held[k];
            if !supporting && !stays[k] {
                out[sibs[k]] = match (before_it, next_fixed[k]) {
                    (Some(a), _) => Place::After(a),
                    (None, Some(b)) => Place::Before(b),
                    (None, None) => Place::Append,
                };
            }
            if fixed[k] || !supporting {
                before_it = Some(sibs[k]);
            }
        }
    }
    out
}

/// The indices of a longest increasing subsequence of `values`, which are distinct; of all of
/// them, the one whose indices come first, so that a tie moves the later block.
fn longest_increasing(values: &[usize]) -> Vec<usize> {
    // `length[i]`: the longest increasing subsequence that starts at `i`. `heads[n]` is the
    // greatest value that starts one of length n + 1, so `heads` only falls.
    let mut length = vec![0; values.len()];
    let mut heads: Vec<usize> = vec![];
    for (i, &v) in values.iter().enumerate().rev() {
        let n = heads.partition_point(|&h| h > v);
        match heads.get_mut(n) {
            Some(head) => *head = v,
            None => heads.push(v),
        }
        length[i] = n + 1;
    }
    let mut left = heads.len();
    let mut last = None;
    let mut out = Vec::with_capacity(left);
    for (i, &v) in values.iter().enumerate() {
        if left > 0 && length[i] == left && last.is_none_or(|l| v > l) {
            out.push(i);
            last = Some(v);
            left -= 1;
        }
    }
    out
}

/// Renders the stored doc `doc` as the markdown read gives it and reads it back. A doc that the
/// read cannot carry is refused, so that no write of its text can damage it: the refusal names
/// the first block that does not come back as it is.
fn check_reads_back(
    pack: &Pack,
    stored: &Materialized,
    doc: &BlockId,
    statuses: &BTreeMap<BlockId, String>,
) -> Result<(), RdyError> {
    let (first, cause) = match first_changed(pack, stored, doc, statuses) {
        Ok(None) => return Ok(()),
        Ok(Some(first)) => (Some(first), None),
        // the read refused its own text: the first block that it also refuses on its own
        Err(e) => {
            let first = reading_order(stored, doc).into_iter().skip(1).find(|b| {
                let alone = alone(stored, b);
                !matches!(first_changed(pack, &alone, doc, statuses), Ok(None))
            });
            (first.map(|b| b.id.clone()), Some(e))
        }
    };
    let of = match first {
        Some(id) if id != *doc => format!("block {id} of doc {doc}"),
        _ => format!("doc {doc}"),
    };
    let mut message = format!("{of} does not read back unchanged from its Markdown read");
    if let Some(e) = &cause {
        message = format!("{message}: {}", e.message);
    }
    let mut out = refusal(
        message,
        "change this doc with create, update, move and delete ops",
    );
    if let Some(e) = cause {
        out.code = e.code;
    }
    Err(out)
}

/// `b` with the blocks above it, and nothing else.
fn alone(stored: &Materialized, b: &Block) -> Materialized {
    let mut chain = vec![];
    let mut cur = Some(b);
    for _ in 0..stored.len() {
        let Some(b) = cur else { break };
        chain.push(Op::Create { block: b.clone() });
        if b.block_type == tree::DOC {
            break;
        }
        cur = b.parent.as_ref().and_then(|p| stored.get(p));
    }
    Materialized::default().with(&chain)
}

/// The first block that the doc's own read does not give back as it is stored: its content, or
/// for a content block its parent or its place among the others. The doc stands for its title.
/// A supporting block never moves, so where the read puts it does not matter.
fn first_changed(
    pack: &Pack,
    stored: &Materialized,
    doc: &BlockId,
    statuses: &BTreeMap<BlockId, String>,
) -> Result<Option<BlockId>, RdyError> {
    let text = render_doc(pack, stored, doc, statuses);
    let got = read_doc(pack, stored, doc, statuses, &text)?;
    if got.title.is_some() {
        return Ok(Some(doc.clone()));
    }
    let supporting = |b: &Block| pack.class_of(&b.block_type) == TypeClass::Supporting;
    let order = reading_order(stored, doc);
    let content: Vec<&Block> = order
        .iter()
        .skip(1)
        .copied()
        .filter(|b| !supporting(b))
        .collect();
    let mut read = got.nodes.iter().filter(|n| match &n.block {
        NodeBlock::Anchored { id, .. } => !stored.get(id).is_some_and(supporting),
        NodeBlock::New { .. } => true,
    });
    for b in &content {
        match read.next() {
            Some(Node {
                parent,
                block: NodeBlock::Anchored { id, changes },
            }) if *id == b.id => {
                let parent = match parent.map(|p| &got.nodes[p].block) {
                    None => Some(doc),
                    Some(NodeBlock::Anchored { id, .. }) => Some(id),
                    Some(NodeBlock::New { .. }) => None,
                };
                if !changes.is_empty() || parent != b.parent.as_ref() {
                    return Ok(Some(b.id.clone()));
                }
            }
            // the blocks before it came back whole, so anything else here is its text
            _ => return Ok(Some(b.id.clone())),
        }
    }
    if read.next().is_some() {
        return Ok(Some(content.last().map_or(doc, |b| &b.id).clone()));
    }
    let given: BTreeSet<&BlockId> = got
        .nodes
        .iter()
        .filter_map(|n| match &n.block {
            NodeBlock::Anchored { id, .. } => Some(id),
            NodeBlock::New { .. } => None,
        })
        .collect();
    Ok(order
        .iter()
        .skip(1)
        .find(|b| !given.contains(&b.id))
        .map(|b| b.id.clone()))
}
