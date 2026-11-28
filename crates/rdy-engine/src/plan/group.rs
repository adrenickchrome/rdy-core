//! Grouped plan answers (D-MPJM0, D-ME2HD, O13, O14): one answer that covers every open item a
//! group names, and the bulk repin that a `confirm` group may bring. A group is a filter on the
//! items of a change plan. It expands to one answer per matched item, so the store keeps one
//! answer per item and a plan read shows each item with its own answer.
//!
//! # One neighbor confirm per subject (D-TQ304)
//!
//! A plan keeps one computed cell per (cause, subject, kind) ([`PlanCandidate`]) and one sealed
//! item per cell. A read projects the `confirm` cells of edge `neighbor` that share a subject
//! into one logical item ([`logical_items`]): its causes sorted by full block id, ascending
//! bytes, and its id [`neighbor_item_id`] over the subject and that cause list. Every other cell
//! is a logical item of its own, with its own id. An answer to a logical item is one stored
//! answer per cell, each with the same act, reason, author and subject content, and as its cause
//! evidence the digest of the whole cause set ([`neighbor_evidence`]). A recorded group answer
//! holds only when every cell carries it with the current digest ([`cell_answers`]): a new
//! cause, a changed cause or subject content, or a partial or mixed record lapses it.
use super::compute::{ComputedPlan, PlanCandidate};
use crate::consequence::NEIGHBOR_EDGE;
use crate::error::{E_BAD_INPUT, E_PLAN_ITEM};
use crate::{Materialized, OpInput, RdyError};
use rdy_model::plan::{PlanAct, PlanAnswer, PlanKind, PlanOutcome, SealedItem};
use rdy_model::{BlockId, Hash, Tracking};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// The domain prefix of [`neighbor_item_id`].
pub const NEIGHBOR_ITEM_DOMAIN: &[u8] = b"rdy-neighbor-item-1\0";

/// The domain prefix of [`neighbor_evidence`].
pub const NEIGHBOR_EVIDENCE_DOMAIN: &[u8] = b"rdy-neighbor-evidence-1\0";

/// Whether a cell of `kind` on `edge` joins its subject's one logical neighbor confirm.
pub(crate) fn is_grouped(kind: PlanKind, edge: &str) -> bool {
    kind == PlanKind::Confirm && edge == NEIGHBOR_EDGE
}

/// `domain`, the subject and the cause list, each length a little-endian u32: the subject's
/// length and UTF-8 bytes, the number of causes, then each cause's length and UTF-8 bytes.
fn subject_causes(domain: &[u8], subject: &str, causes: &[&BlockId]) -> Vec<u8> {
    let len = |n: usize| u32::try_from(n).unwrap_or(u32::MAX).to_le_bytes();
    let mut bytes = Vec::with_capacity(
        domain.len()
            + 8
            + subject.len()
            + causes.iter().map(|c| 4 + c.as_str().len()).sum::<usize>(),
    );
    bytes.extend_from_slice(domain);
    bytes.extend_from_slice(&len(subject.len()));
    bytes.extend_from_slice(subject.as_bytes());
    bytes.extend_from_slice(&len(causes.len()));
    for c in causes {
        bytes.extend_from_slice(&len(c.as_str().len()));
        bytes.extend_from_slice(c.as_str().as_bytes());
    }
    bytes
}

/// The id of the logical neighbor confirm of `subject` whose causes are `causes`, sorted by
/// full block id and distinct: BLAKE3 over [`NEIGHBOR_ITEM_DOMAIN`] and the subject and cause
/// list. Shown with the `pi-` prefix and width of every item.
pub fn neighbor_item_id(subject: &str, causes: &[&BlockId]) -> Hash {
    Hash::of(&subject_causes(NEIGHBOR_ITEM_DOMAIN, subject, causes))
}

/// The cause evidence every answer to a logical neighbor confirm binds: BLAKE3 over
/// [`NEIGHBOR_EVIDENCE_DOMAIN`], the subject and cause list of [`neighbor_item_id`], then each
/// cause's full 32-byte content hash in that order.
pub fn neighbor_evidence(subject: &str, causes: &[(&BlockId, Hash)]) -> Hash {
    let ids: Vec<&BlockId> = causes.iter().map(|(c, _)| *c).collect();
    let mut bytes = subject_causes(NEIGHBOR_EVIDENCE_DOMAIN, subject, &ids);
    for (_, h) in causes {
        bytes.extend_from_slice(&h.0);
    }
    Hash::of(&bytes)
}

/// One logical item of a plan: a neighbor confirm's cells of one subject, or one other cell.
#[derive(Clone, Debug)]
pub(crate) struct LogicalItem<'c> {
    /// The logical id: [`neighbor_item_id`] for a neighbor confirm, else the cell's id.
    pub(crate) id: Hash,
    /// The cells, by full cause id; one for an item that is not a neighbor confirm.
    pub(crate) cells: Vec<&'c PlanCandidate>,
    /// The cause evidence an answer binds: [`neighbor_evidence`], or the cell's cause hash.
    pub(crate) evidence: Hash,
}

impl<'c> LogicalItem<'c> {
    /// The first cell: the item's kind, subject, edge, subject content and first cause.
    pub(crate) fn first(&self) -> &'c PlanCandidate {
        self.cells[0]
    }

    /// The causes, in order.
    pub(crate) fn causes(&self) -> impl Iterator<Item = &'c BlockId> + '_ {
        self.cells.iter().map(|c| &c.cause)
    }

    /// Whether the version closes every cell itself (a computed close).
    pub(crate) fn computed_closed(&self) -> bool {
        self.cells.iter().all(|c| c.close.is_some())
    }

    /// The computed close of the item when every cell has one ([`reduce`] of them).
    pub(crate) fn close(&self) -> Option<PlanOutcome> {
        if !self.computed_closed() {
            return None;
        }
        Some(reduce(self.cells.iter().filter_map(|c| c.close)))
    }

    /// The cells the version leaves open.
    pub(crate) fn open_cells(&self) -> impl Iterator<Item = &'c PlanCandidate> + '_ {
        self.cells.iter().copied().filter(|c| c.close.is_none())
    }

    /// Whether the item stands on stable content: its first cell's subject (every cell shares
    /// it).
    pub(crate) fn stable(&self) -> bool {
        self.cells.iter().any(|c| c.stable)
    }
}

/// The outcome of a logical item whose cells end in `outcomes` and none is open: the first of
/// deferred, confirmed, updated and repinned that one holds (D-TQ304), the complete outcomes of
/// a confirm cell; a single cell keeps its own.
pub(crate) fn reduce(outcomes: impl IntoIterator<Item = PlanOutcome>) -> PlanOutcome {
    const ORDER: [PlanOutcome; 4] = [
        PlanOutcome::Deferred,
        PlanOutcome::Confirmed,
        PlanOutcome::Updated,
        PlanOutcome::Repinned,
    ];
    let all: Vec<PlanOutcome> = outcomes.into_iter().collect();
    if all.contains(&PlanOutcome::Open) {
        return PlanOutcome::Open;
    }
    ORDER
        .into_iter()
        .find(|o| all.contains(o))
        .or_else(|| all.first().copied())
        .unwrap_or(PlanOutcome::Open)
}

/// The logical items of `computed`, sorted by logical id (see the module docs). The cells of a
/// neighbor confirm are its subject's confirm cells of edge `neighbor`; every other cell stands
/// alone.
pub(crate) fn logical_items(computed: &ComputedPlan) -> Vec<LogicalItem<'_>> {
    let mut groups: BTreeMap<&str, Vec<&PlanCandidate>> = BTreeMap::new();
    let mut out: Vec<LogicalItem<'_>> = Vec::with_capacity(computed.items.len());
    for c in &computed.items {
        if is_grouped(c.kind, &c.edge) {
            groups.entry(c.subject.as_str()).or_default().push(c);
        } else {
            out.push(LogicalItem {
                id: c.id,
                cells: vec![c],
                evidence: c.cause_hash,
            });
        }
    }
    for (subject, mut cells) in groups {
        cells.sort_by(|a, b| a.cause.as_str().as_bytes().cmp(b.cause.as_str().as_bytes()));
        cells.dedup_by(|a, b| a.cause == b.cause);
        let causes: Vec<&BlockId> = cells.iter().map(|c| &c.cause).collect();
        let hashes: Vec<(&BlockId, Hash)> =
            cells.iter().map(|c| (&c.cause, c.cause_hash)).collect();
        out.push(LogicalItem {
            id: neighbor_item_id(subject, &causes),
            evidence: neighbor_evidence(subject, &hashes),
            cells,
        });
    }
    out.sort_by_key(|l| l.id);
    out
}

/// A logical item's recorded answer, as `answers` (sorted by item) hold it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Recorded<'a> {
    /// No cell has an answer.
    None,
    /// Every cell holds the same answer with the current subject content and cause evidence:
    /// the first cell's.
    Valid(&'a PlanAnswer),
    /// A cell has an answer, but the item's answer lapsed: `subject` when the subject content
    /// moved, else the cause it names (a cell with no answer, else the first cause).
    Lapsed { subject: bool, cause: &'a BlockId },
}

/// The answer of cell `c` in `answers` (sorted by item).
fn answer_of<'a>(answers: &'a [PlanAnswer], c: &PlanCandidate) -> Option<&'a PlanAnswer> {
    answers
        .binary_search_by(|a| a.item.cmp(&c.id))
        .ok()
        .map(|i| &answers[i])
}

/// The recorded answer of `l` (see [`Recorded`]). A single cell holds its answer when it names
/// the cell's current subject and cause content. A neighbor confirm holds one only when every
/// cell carries an answer of the same act, reason, author and subject content, each binding the
/// item's current cause evidence; a partial, mixed or stale record holds none.
pub(crate) fn recorded<'a, 'c>(l: &LogicalItem<'c>, answers: &'a [PlanAnswer]) -> Recorded<'a>
where
    'c: 'a,
{
    let first = l.first();
    let found: Vec<Option<&PlanAnswer>> = l.cells.iter().map(|c| answer_of(answers, c)).collect();
    let Some(any) = found.iter().flatten().next() else {
        return Recorded::None;
    };
    let subject = found
        .iter()
        .flatten()
        .any(|a| a.subject != first.subject_hash);
    let missing = l
        .cells
        .iter()
        .zip(&found)
        .find(|(_, a)| a.is_none())
        .map(|(c, _)| &c.cause);
    let same = |a: &PlanAnswer| {
        a.act == any.act && a.reason == any.reason && a.by == any.by && a.subject == any.subject
    };
    let complete = missing.is_none() && found.iter().flatten().all(|a| same(a));
    if complete && !subject && found.iter().flatten().all(|a| a.cause == l.evidence) {
        return Recorded::Valid(any);
    }
    Recorded::Lapsed {
        subject,
        cause: missing.unwrap_or(&first.cause),
    }
}

/// The outcome an act gives a cell.
pub(crate) fn act_outcome(act: PlanAct) -> PlanOutcome {
    match act {
        PlanAct::Confirm => PlanOutcome::Confirmed,
        PlanAct::Done => PlanOutcome::Done,
        PlanAct::Defer => PlanOutcome::Deferred,
        PlanAct::Dismiss => PlanOutcome::Dismissed,
    }
}

/// The answer that holds for each cell of `computed` with `answers` (sorted by item), by cell
/// id: the cell's own stored answer, when its logical item's recorded answer is valid
/// ([`recorded`]). A computed close still wins over it.
pub(crate) fn cell_answers<'a>(
    computed: &ComputedPlan,
    answers: &'a [PlanAnswer],
) -> BTreeMap<Hash, &'a PlanAnswer> {
    let mut out = BTreeMap::new();
    for l in logical_items(computed) {
        if let Recorded::Valid(_) = recorded(&l, answers) {
            for c in &l.cells {
                if let Some(a) = answer_of(answers, c) {
                    out.insert(c.id, a);
                }
            }
        }
    }
    out
}

/// The sealed outcome of cell `c` with the valid cell answers `valid` ([`cell_answers`]): its
/// computed close, else its answer's, else open.
pub(crate) fn cell_outcome(c: &PlanCandidate, valid: &BTreeMap<Hash, &PlanAnswer>) -> PlanOutcome {
    if let Some(close) = c.close {
        return close;
    }
    valid
        .get(&c.id)
        .map_or(PlanOutcome::Open, |a| act_outcome(a.act))
}

/// One sealed logical item: a neighbor confirm's sealed cells of one subject, or one other
/// sealed item, as an encoding-2 seal groups them (no current cause is read).
pub(crate) struct SealedGroup<'s> {
    pub(crate) id: Hash,
    pub(crate) cells: Vec<&'s SealedItem>,
}

impl<'s> SealedGroup<'s> {
    /// The item's outcome ([`reduce`] of its cells').
    pub(crate) fn outcome(&self) -> PlanOutcome {
        reduce(self.cells.iter().map(|c| c.outcome))
    }
}

/// The logical items of a seal's `items` (sorted by item): for a seal of PLAN encoding 2
/// (`grouped`), each subject's sealed neighbor confirms are one item with the neighbor id of its
/// stored causes; otherwise, and for every other item, one item per sealed item. Sorted by
/// logical id.
pub(crate) fn sealed_groups(items: &[SealedItem], grouped: bool) -> Vec<SealedGroup<'_>> {
    let mut groups: BTreeMap<&str, Vec<&SealedItem>> = BTreeMap::new();
    let mut out = Vec::with_capacity(items.len());
    for i in items {
        if grouped && is_grouped(i.kind, &i.edge) {
            groups.entry(i.subject.as_str()).or_default().push(i);
        } else {
            out.push(SealedGroup {
                id: i.id,
                cells: vec![i],
            });
        }
    }
    for (subject, mut cells) in groups {
        cells.sort_by(|a, b| a.cause.as_str().as_bytes().cmp(b.cause.as_str().as_bytes()));
        cells.dedup_by(|a, b| a.cause == b.cause);
        let causes: Vec<&BlockId> = cells.iter().map(|c| &c.cause).collect();
        out.push(SealedGroup {
            id: neighbor_item_id(subject, &causes),
            cells,
        });
    }
    out.sort_by_key(|g| g.id);
    out
}

/// The values `follow_up` takes, as the refusal lists them.
const FOLLOW_UPS: &str = "update, reaffirm or confirm";

/// A filter on the open items of a change plan (O13). It holds at least one field; the fields
/// AND together.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanGroup {
    /// The item's kind.
    #[serde(default)]
    pub kind: Option<PlanKind>,
    /// `update`, `reaffirm`, or `confirm` (a confirm and a rejustify item).
    #[serde(default)]
    pub follow_up: Option<String>,
    /// The doc id of the item's subject in the version's final state.
    #[serde(default)]
    pub doc: Option<String>,
    /// The item's edge.
    #[serde(default)]
    pub edge: Option<String>,
}

impl PlanGroup {
    /// The kinds a `follow_up` value names, or the refusal.
    fn follow_up_kinds(&self) -> Result<Option<&'static [PlanKind]>, RdyError> {
        Ok(match self.follow_up.as_deref() {
            None => None,
            Some("update") => Some(&[PlanKind::Update]),
            Some("reaffirm") => Some(&[PlanKind::Reaffirm]),
            Some("confirm") => Some(&[PlanKind::Confirm, PlanKind::Rejustify]),
            Some(other) => {
                return Err(RdyError::new(
                    E_BAD_INPUT,
                    format!(
                        "group follow_up {} is not {FOLLOW_UPS}",
                        crate::views::clip(other)
                    ),
                    format!("pass {FOLLOW_UPS}"),
                ));
            }
        })
    }

    /// Whether `c` is in the group: every field the group holds agrees. `follow_up` is the
    /// kinds it names (`follow_up_kinds`), and `m` is the version's final state, for `doc`.
    fn matches(&self, c: &PlanCandidate, follow_up: Option<&[PlanKind]>, m: &Materialized) -> bool {
        self.kind.is_none_or(|k| c.kind == k)
            && follow_up.is_none_or(|ks| ks.contains(&c.kind))
            && self.edge.as_deref().is_none_or(|e| c.edge == e)
            && self.doc.as_deref().is_none_or(|d| {
                BlockId::parse(&c.subject)
                    .ok()
                    .and_then(|id| m.doc_of(&id))
                    .is_some_and(|doc| doc.id.as_str() == d)
            })
    }

    /// The open logical items of `computed` that the group names ([`logical_items`]), in plan
    /// order, by logical id: every cell of a matched neighbor confirm comes with it. A group
    /// with no field is `E_BAD_INPUT`, an unknown `follow_up` is `E_BAD_INPUT`, and a group that
    /// matches no open item is `E_PLAN_ITEM` (O13). `open` is the logical ids of the open items.
    pub(crate) fn expand<'c>(
        &self,
        computed: &'c ComputedPlan,
        open: &BTreeSet<rdy_model::Hash>,
        m: &Materialized,
        scope: &str,
    ) -> Result<Vec<LogicalItem<'c>>, RdyError> {
        if self.kind.is_none()
            && self.follow_up.is_none()
            && self.doc.is_none()
            && self.edge.is_none()
        {
            return Err(RdyError::new(
                E_BAD_INPUT,
                "a group names at least one of kind, follow_up, doc and edge",
                "pass one of kind, follow_up, doc and edge",
            ));
        }
        let follow_up = self.follow_up_kinds()?;
        // a logical item's cells share kind, subject and edge, so its first cell decides
        let matched: Vec<LogicalItem<'c>> = logical_items(computed)
            .into_iter()
            .filter(|l| open.contains(&l.id) && self.matches(l.first(), follow_up, m))
            .collect();
        if matched.is_empty() {
            return Err(RdyError::new(
                E_PLAN_ITEM,
                format!("the group matches no open item of the change plan for {scope}"),
                super::api::open_items_fix(open.len()),
            ));
        }
        Ok(matched)
    }
}

/// The repin ops of the items a `repin: true` group matched (O14): one op per subject block
/// that holds a pin to change, its `targets` the causes of its confirm items, sorted by block.
/// Only a confirm item repins: a matched neighbor update keeps its reasoned confirm (D-XDWH6).
/// An item whose subject is not a block of `m`, whose cause is gone or not cited by its subject,
/// or whose pin is already current adds no op. It still gets its answer.
pub(crate) fn repin_ops(
    m: &Materialized,
    tracking: &Tracking,
    items: &[&PlanCandidate],
) -> Vec<OpInput> {
    let mut by_block: BTreeMap<BlockId, BTreeSet<BlockId>> = BTreeMap::new();
    for c in items.iter().filter(|c| c.kind == PlanKind::Confirm) {
        let Ok(subject) = BlockId::parse(&c.subject) else {
            continue;
        };
        let (Some(block), Some(cause)) = (m.get(&subject), m.get(&c.cause)) else {
            continue;
        };
        if subject == c.cause {
            continue;
        }
        let cited = block.ref_tokens().contains(c.cause.as_str())
            || block.links.values().flatten().any(|l| l.target == c.cause);
        if cited && block.pins.get(&c.cause) != Some(&cause.content_hash_with(tracking)) {
            by_block.entry(subject).or_default().insert(c.cause.clone());
        }
    }
    by_block
        .into_iter()
        .map(|(id, causes)| OpInput::Repin {
            id: id.to_string(),
            base: None,
            targets: causes.iter().map(ToString::to_string).collect(),
            code: false,
        })
        .collect()
}
