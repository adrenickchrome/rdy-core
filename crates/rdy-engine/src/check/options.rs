//! The landing projection (D-JQD5X, review I1): the canon a version's landing gives, with the
//! acceptance change's deterministic updates applied: each written, surviving proposed decision
//! accepted, the considered options of a choice written into its decision (D-8GR43), and the key
//! and placement rewrites of K1 and D-TX3KH. It also writes again the options that the landing
//! of a set-aside choice added to a decision that a replay proposes again (D-QSQ1Y,
//! [`CarriedOptions`]). Readiness reads it before its rule checks and card
//! facts; the landing builds its acceptance change from it. Both read the same function, so the
//! transformations exist once.
//!
//! It reads captured state, writes nothing and invents no clock value: the landing alone stamps
//! `decided_at` on the accepted decisions.
use crate::alt::alt_label;
use crate::error::{E_ALT_DECISION, E_STALE_BASE, RdyError};
use crate::gate::{ProposalRef, applied_ops, changes_of, rekeyable_in};
use crate::materialize::Materialized;
use crate::readiness::check::{held, landing_acceptance, replay_exempt};
use crate::{ReadState, Scope};
use rdy_model::{AltSet, BlockId, Change};
use rdy_model::{FieldValue, Hash, Op, Proposal, decision};
use rdy_store::StoreError;
use std::collections::{BTreeMap, BTreeSet};

/// The card fact that lists the keys the landing assigns that the version's own changes do not
/// write (TASK-1277), right after `Decisions`. Absent when every key lands as written.
pub const KEYS_FACT: &str = "Keys";
/// The card fact that lists the considered options, after `Keys`: the choice's line, and one
/// line for each decision with carried options, in the order of the decisions' ids.
pub const CONSIDERED_OPTIONS_FACT: &str = "Considered options";
/// The card fact that binds the alternative set's version, after the `Considered options` lines.
pub const ALTERNATIVE_SET_FACT: &str = "Alternative set";

/// What a choosing version's landing writes into a decision's `options`: the set, its version
/// now, the decision, and the full list (the authored options in their order, then each
/// unchosen member). Never a stored record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsideredOptions {
    pub set: Hash,
    pub set_version: Hash,
    pub decision: BlockId,
    pub entries: Vec<String>,
}

impl ConsideredOptions {
    /// The `Considered options` fact's value: the options the landing writes, as a compact JSON
    /// array in their order.
    pub fn fact_value(&self) -> String {
        json_list(&self.entries)
    }

    /// The `Alternative set` fact's value: `<set label>@<full set version hash>`.
    pub fn set_value(&self) -> String {
        format!("{}@{}", alt_label(&self.set), self.set_version)
    }
}

/// What the landing writes into the `options` of a decision that a replay proposes again, where
/// the landing that carried the replay's source added options to it (D-QSQ1Y): the full list,
/// the options the version holds in their order, then those of that landing, none twice. The
/// version makes no choice with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CarriedOptions {
    pub decision: BlockId,
    pub entries: Vec<String>,
}

impl CarriedOptions {
    /// The `Considered options` fact's value: the decision, then the list as
    /// [`ConsideredOptions::fact_value`] writes it.
    fn fact_value(&self) -> String {
        format!("{} {}", self.decision, json_list(&self.entries))
    }
}

fn json_list(entries: &[String]) -> String {
    serde_json::to_string(entries).expect("a list of strings serializes")
}

/// The values of the `Considered options` facts, in the order of the decisions' ids: the
/// choice's line, with no id, and one line for each carried decision. `carried` never names the
/// choice's decision ([`landing_projection`] merges it into the choice's list).
pub fn option_fact_values(
    considered: Option<&ConsideredOptions>,
    carried: &[CarriedOptions],
) -> Vec<String> {
    let mut lines: BTreeMap<&BlockId, String> = carried
        .iter()
        .map(|c| (&c.decision, c.fact_value()))
        .collect();
    if let Some(c) = considered {
        lines.insert(&c.decision, c.fact_value());
    }
    lines.into_values().collect()
}

/// The landing projection of a version: the projected canon, the acceptance change's
/// deterministic updates (one per block, each on its authored base, before the landing clock is
/// added), the considered options of its choice and the options it carries from the landings of
/// its replays' sources.
#[derive(Clone, Debug)]
pub struct LandingProjection {
    pub candidate: Materialized,
    pub updates: Vec<Op>,
    pub considered: Option<ConsideredOptions>,
    /// D-QSQ1Y: the carried options of each decision the choice does not name, by id.
    pub carried: Vec<CarriedOptions>,
    /// The key the landing assigns to each block whose key differs from the one the version's
    /// own changes write (K1's re-derived keys), by id.
    pub keys: BTreeMap<BlockId, String>,
}

/// The `Keys` fact's value of `keys` ([`LandingProjection::keys`]): `<id> <key>` for each block,
/// in id order, joined with `, `. None when every key lands as written.
pub fn keys_fact_value(keys: &BTreeMap<BlockId, String>) -> Option<String> {
    (!keys.is_empty()).then(|| {
        keys.iter()
            .map(|(id, k)| format!("{id} {k}"))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// The keys K1 re-derives when version `p` lands on canon, whose authored prospective canon is
/// `authored`: the [`LandingProjection::keys`] of its projection, without the rest of it. When
/// the version carries options ([`CarriedOptions`]), its card needs the whole projection: the
/// inner `Err` hands them to it ([`landing_projection_with`]).
pub fn assigned_keys(
    st: &ReadState,
    p: &Proposal,
    authored: &Materialized,
) -> Result<Result<BTreeMap<BlockId, String>, Vec<CarriedOptions>>, RdyError> {
    let changes = changes_of(st, &p.changes)?;
    let applied = st.landing_order(&changes);
    let carried = carried_options(st, &changes, &applied, authored)?;
    if !carried.is_empty() {
        return Ok(Err(carried));
    }
    let canon = st.materialized(&Scope::Canon)?;
    let vm = st.materialized(&Scope::View(p.view.clone()))?;
    Ok(Ok(rederived(&changes, &applied, &canon, &vm, authored)
        .into_iter()
        .collect()))
}

/// K1 (FW-PR3): the keys rdy derives again, past the keys view `vm` holds, for the blocks the
/// changes at `applied` create or re-key on `canon`, whose prospective canon is `authored`.
fn rederived(
    changes: &[Change],
    applied: &[usize],
    canon: &Materialized,
    vm: &Materialized,
    authored: &Materialized,
) -> Vec<(BlockId, String)> {
    crate::keys::rederive(authored, &rekeyable_in(changes, applied, canon), vm)
}

/// The decision blocks `changes` create or update.
fn written_decisions(changes: &[Change]) -> BTreeSet<BlockId> {
    let mut ids = BTreeSet::new();
    for c in changes {
        for op in &c.ops {
            if let Op::Create { block } | Op::Update { block, .. } = op
                && block.block_type == decision::DECISION
            {
                ids.insert(block.id.clone());
            }
        }
    }
    ids
}

/// The considered options of version `pref` (record `p`) in its authored prospective canon
/// `candidate` (D-8GR43, O11). None when the version chooses nothing. The target is the
/// proposed decision the version's changes create, still in `candidate`, that has an outgoing
/// `answers` link to the set's question; else the only proposed decision they create. A canon
/// decision is never a target. Two answers, no created decision, or several without one answer
/// is `E_ALT_DECISION`. Each entry reads `<label> (<set label>/<view>, not chosen)`, for each
/// unchosen member in the set's member order, after the target's authored options.
///
/// A store that no `alt/` ref of the set is in (a hub's holder) reads the set's held first
/// version: its question is the one every later version keeps, and its members are those the
/// set was created with.
pub fn considered_options(
    st: &ReadState,
    pref: &ProposalRef,
    p: &Proposal,
    candidate: &Materialized,
) -> Result<Option<ConsideredOptions>, RdyError> {
    let Some(choice) = &p.alternative else {
        return Ok(None);
    };
    let (stable, version, set) = match held_first_version(st, &choice.set)? {
        Some(set) => (choice.set, choice.set, set),
        None => st.resolve_alt(&choice.set.to_string())?,
    };
    let label = alt_label(&stable);
    let changes = changes_of(st, &p.changes)?;
    let mut created = BTreeSet::new();
    for c in &changes {
        for op in &c.ops {
            if let Op::Create { block } = op
                && block.block_type == decision::DECISION
            {
                created.insert(block.id.clone());
            }
        }
    }
    let proposed: Vec<&rdy_model::Block> = created
        .iter()
        .filter_map(|id| candidate.get(id))
        .filter(|b| decision::status(b) == Some(decision::DecisionStatus::Proposed))
        .collect();
    let answering: Vec<&&rdy_model::Block> = match &set.question {
        Some(q) => proposed
            .iter()
            .filter(|b| {
                b.links
                    .get(decision::ANSWERS)
                    .is_some_and(|ls| ls.iter().any(|l| l.target == *q))
            })
            .collect(),
        None => vec![],
    };
    let target = match (answering.as_slice(), proposed.as_slice()) {
        ([one], _) => *one,
        ([], [only]) => only,
        _ => {
            return Err(RdyError::new(
                E_ALT_DECISION,
                format!(
                    "{pref} chooses in {label} but names no decision for the considered options"
                ),
                "answer the set's question with one decision, or create exactly one decision: rdy_decide / rdy new decision",
            ));
        }
    };
    let mut entries = text_options(target);
    entries.extend(
        set.members
            .iter()
            .filter(|m| m.view != choice.member)
            .map(|m| format!("{} ({label}/{}, not chosen)", m.label, m.view)),
    );
    Ok(Some(ConsideredOptions {
        set: stable,
        set_version: version,
        decision: target.id.clone(),
        entries,
    }))
}

/// The text items of `block`'s `options`, in order.
fn text_options(block: &rdy_model::Block) -> Vec<String> {
    match block.fields.get("options") {
        Some(FieldValue::List(items)) => items
            .iter()
            .filter_map(|i| i.as_str().map(str::to_string))
            .collect(),
        _ => vec![],
    }
}

/// Appends to `list` each of `more` that it does not hold yet.
fn add_missing(list: &mut Vec<String>, more: Vec<String>) {
    for entry in more {
        if !list.contains(&entry) {
            list.push(entry);
        }
    }
}

/// D-QSQ1Y: the carried options of the version whose changes are `changes`, in landing order
/// `applied`, on its authored prospective canon `authored`, by decision id. A decision has them
/// when it is still proposed there, a change of the version creates it, that change is a replay,
/// and the landing that carried the nearest source any landing carried added options to it. The
/// landings are those that canon's chain and the `replaced/` marks reach through `prev` and
/// `rebased_from`, read once and only when a decision can have them.
fn carried_options(
    st: &ReadState,
    changes: &[Change],
    applied: &[usize],
    authored: &Materialized,
) -> Result<Vec<CarriedOptions>, RdyError> {
    let mut creators: BTreeMap<&BlockId, &Change> = BTreeMap::new();
    for &i in applied {
        for op in &changes[i].ops {
            if let Op::Create { block } = op
                && block.block_type == decision::DECISION
            {
                creators.insert(&block.id, &changes[i]);
            }
        }
    }
    creators.retain(|id, c| {
        c.links.replayed_from.is_some()
            && authored.get(id).and_then(decision::status)
                == Some(decision::DecisionStatus::Proposed)
    });
    if creators.is_empty() {
        return Ok(vec![]);
    }
    let reader = st.reader();
    let head: Vec<Hash> = st.canon_head().into_iter().collect();
    // each change a retained landing carries, with those landings
    let mut carriers: BTreeMap<Hash, Vec<Hash>> = BTreeMap::new();
    for landing in crate::version::retained_landings(reader, &head)? {
        for change in reader.landing(&landing)?.changes {
            carriers.entry(change).or_default().push(landing);
        }
    }
    let mut out = vec![];
    for (id, creator) in creators {
        let mut carried_by: &[Hash] = &[];
        replay_exempt(st, creator, None, |source| {
            let found = carriers.get(&source.id());
            carried_by = found.map_or(&[], Vec::as_slice);
            Ok(found.is_some())
        })?;
        for landing in carried_by {
            let added = accepted_options(st, landing, id)?;
            if added.is_empty() {
                continue;
            }
            let block = authored
                .get(id)
                .expect("a proposed decision is in the prospective canon");
            let mut entries = text_options(block);
            add_missing(&mut entries, added);
            out.push(CarriedOptions {
                decision: id.clone(),
                entries,
            });
            break;
        }
    }
    Ok(out)
}

/// The options that the acceptance change of landing `landing` added to decision `id`: the text
/// items of its block that its base does not hold. The acceptance change is the one the record
/// names ([`landing_acceptance`]), or the replay of it that the landing holds. Empty when the
/// landing has none, and when a removal erased the change's content or its base's.
fn accepted_options(st: &ReadState, landing: &Hash, id: &BlockId) -> Result<Vec<String>, RdyError> {
    let reader = st.reader();
    let record = reader.landing(landing)?;
    let Some(acceptance) = landing_acceptance(reader, &record)? else {
        return Ok(vec![]);
    };
    for h in &record.changes {
        let Some(change) = held(reader.change(h))? else {
            continue;
        };
        if *h != acceptance && !replay_exempt(st, &change, Some(acceptance), |_| Ok(false))? {
            continue;
        }
        if !crate::sync_redaction::removed_ops(reader, h)?.is_empty() {
            return Ok(vec![]);
        }
        for op in &change.ops {
            let Op::Update { base, block } = op else {
                continue;
            };
            if block.id != *id
                || reader
                    .redaction_of(rdy_store::kinds::BLOCK, base)?
                    .is_some()
            {
                continue;
            }
            let Some(old) = held(reader.get_block(base))? else {
                continue;
            };
            let had = text_options(&old);
            let mut added = text_options(block);
            added.retain(|e| !had.contains(e));
            return Ok(added);
        }
    }
    Ok(vec![])
}

/// The first version of set `set`, held by a store whose `alt/` refs do not name the set. None
/// when a ref names it, when the store does not hold it, and for any later version.
fn held_first_version(st: &ReadState, set: &Hash) -> Result<Option<AltSet>, RdyError> {
    if st.coord_heads.alt_sets.contains_key(set) {
        return Ok(None);
    }
    match st.reader().alt_set(set) {
        Ok(v) => Ok((v.stable.is_none() && v.prev.is_none()).then_some(v)),
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The canon the considered options' target is looked for in, when the version is judged for a
/// landing with the acceptance change `acceptance`: `canon` with the version's changes in
/// landing order, without the one that is that change or a replay of it. That change has
/// already accepted the target, so only the canon before it shows the target as proposed
/// (D-0WWYR: as a fresh propose would). None when no change of the version is one.
fn before_acceptance(
    st: &ReadState,
    canon: &Materialized,
    changes: &[Change],
    applied: &[usize],
    acceptance: Option<Hash>,
) -> Result<Option<Materialized>, RdyError> {
    let mut others = vec![];
    for &i in applied {
        if !replay_exempt(st, &changes[i], acceptance, |_| Ok(false))? {
            others.push(i);
        }
    }
    Ok((others.len() < applied.len()).then(|| canon.with(&applied_ops(changes, &others))))
}

/// The landing projection of version `pref` (record `p`), whose authored prospective canon is
/// `authored` (canon with its changes, in landing order). The refusals keep the landing's order:
/// a proposed decision, then a re-keyed block, that changed in the view after the proposal
/// (`E_STALE_BASE`, the first of them); a kept or re-keyed placement's own refusal; then the
/// considered options' `E_ALT_DECISION`. The carried options ([`CarriedOptions`]) join their
/// decisions' acceptance updates; they make no choice, so they give no `E_ALT_DECISION`.
///
/// `acceptance` is [`crate::readiness::Candidate::acceptance`]: the acceptance change of the
/// landing the version is judged for, if any. That change has written the considered options
/// already, so the projection does not write them again, and lists them in the order of the
/// accepted block. Its decisions are accepted in `authored`, so there are no carried options
/// either.
pub fn landing_projection(
    st: &ReadState,
    pref: &ProposalRef,
    p: &Proposal,
    authored: &Materialized,
    acceptance: Option<Hash>,
) -> Result<LandingProjection, RdyError> {
    landing_projection_with(st, pref, p, authored, acceptance, None)
}

/// [`landing_projection`], with the version's carried options on `authored` when the caller has
/// read them ([`assigned_keys`]).
pub(crate) fn landing_projection_with(
    st: &ReadState,
    pref: &ProposalRef,
    p: &Proposal,
    authored: &Materialized,
    acceptance: Option<Hash>,
    carried: Option<Vec<CarriedOptions>>,
) -> Result<LandingProjection, RdyError> {
    let changes = changes_of(st, &p.changes)?;
    let applied = st.landing_order(&changes);
    let ops = applied_ops(&changes, &applied);
    let canon = st.materialized(&Scope::Canon)?;
    let vm = st.materialized(&Scope::View(p.view.clone()))?;
    let mut updates: Vec<Op> = vec![];
    let mut stale = vec![];
    // each written proposed decision is accepted; its view must not have moved on from it
    for id in written_decisions(&changes) {
        let Some(b) = authored.get(&id) else {
            continue;
        };
        if decision::status(b) != Some(decision::DecisionStatus::Proposed) {
            continue;
        }
        if vm.get(&id).map(|v| v.version_hash()) != Some(b.version_hash()) {
            stale.push(RdyError::new(
                E_STALE_BASE,
                format!(
                    "decision {id} changed in view {:?} after the proposal was made",
                    p.view
                ),
                format!("the view has later edits to {id}; propose again to include them"),
            ));
            continue;
        }
        let mut acc = b.clone();
        acc.fields
            .insert("status".into(), FieldValue::Str("accepted".into()));
        updates.push(Op::Update {
            base: b.version_hash(),
            block: acc,
        });
    }
    // K1 (FW-PR3): a block landed since the proposal can hold a key rdy derived for a block this
    // version creates; the landing re-derives it, past the keys the view holds
    let re = rederived(&changes, &applied, &canon, &vm, authored);
    let keys: BTreeMap<BlockId, String> = re.iter().cloned().collect();
    for (id, k) in &re {
        let b = authored
            .get(id)
            .expect("a re-derived block is in the prospective canon");
        if vm.get(id).map(|v| v.version_hash()) != Some(b.version_hash()) {
            stale.push(RdyError::new(
                E_STALE_BASE,
                format!(
                    "{id} needs a new key (another block holds its key now), but it changed in view {:?} after the proposal was made",
                    p.view
                ),
                format!("the view has later edits to {id}; propose again to include them"),
            ));
            continue;
        }
        let key = FieldValue::Str(k.clone());
        match find(&mut updates, id) {
            Some(block) => {
                block.fields.insert("key".into(), key);
            }
            None => {
                let mut rekeyed = b.clone();
                rekeyed.fields.insert("key".into(), key);
                updates.push(Op::Update {
                    base: b.version_hash(),
                    block: rekeyed,
                });
            }
        }
    }
    if let Some(e) = stale.into_iter().next() {
        return Err(e);
    }
    // D-TX3KH: a block this version places that would share its order key with a sibling gets a
    // key of its own. D-1FT5Y: a block whose op kept its base's order key, where canon's version
    // differs from that base only by its key, lands with canon's key; it is no placed block, and
    // the re-key reads the candidate with canon's keys.
    let kept = crate::landing_order::kept_places(st.reader(), &canon, authored, &ops)?;
    let with_kept;
    let placing = if kept.is_empty() {
        authored
    } else {
        let restored: Vec<Op> = kept
            .iter()
            .map(|(id, k)| {
                let b = authored
                    .get(id)
                    .expect("a kept block is in the prospective canon");
                let mut at = b.clone();
                at.order = k.clone();
                Op::Update {
                    base: b.version_hash(),
                    block: at,
                }
            })
            .collect();
        with_kept = authored.with(&restored);
        &with_kept
    };
    let mut placed = crate::landing_order::placed(&canon, &ops);
    placed.retain(|id| !kept.contains_key(id));
    let mut order_keys = crate::landing_order::rekeys(&canon, placing, &vm, &placed)?;
    order_keys.extend(kept);
    for (id, k) in &order_keys {
        let b = authored
            .get(id)
            .expect("a re-keyed block is in the prospective canon");
        if vm.get(id).map(|v| v.version_hash()) != Some(b.version_hash()) {
            return Err(crate::landing_order::stale_error(id, &p.view));
        }
        match find(&mut updates, id) {
            Some(block) => block.order = k.clone(),
            None => {
                let mut rekeyed = b.clone();
                rekeyed.order = k.clone();
                updates.push(Op::Update {
                    base: b.version_hash(),
                    block: rekeyed,
                });
            }
        }
    }
    // D-8GR43: the considered options join the target decision's acceptance update
    let before = match &p.alternative {
        Some(_) => before_acceptance(st, &canon, &changes, &applied, acceptance)?,
        None => None,
    };
    let mut considered = considered_options(st, pref, p, before.as_ref().unwrap_or(authored))?;
    // the acceptance change has written the list already: list it as the accepted block holds it
    if before.is_some()
        && let Some(c) = &mut considered
        && let Some(b) = authored.get(&c.decision)
    {
        let mut all = text_options(b);
        add_missing(&mut all, std::mem::take(&mut c.entries));
        c.entries = all;
    }
    let mut carried = match carried {
        Some(read) => read,
        None => carried_options(st, &changes, &applied, authored)?,
    };
    // one list for the decision of a choice: its options now, the carried ones, then the
    // unchosen members
    if let Some(c) = &mut considered
        && let Some(i) = carried.iter().position(|o| o.decision == c.decision)
    {
        let mut all = carried.remove(i).entries;
        add_missing(&mut all, std::mem::take(&mut c.entries));
        c.entries = all;
    }
    if let Some(c) = &considered
        && before.is_none()
    {
        set_options(&mut updates, authored, &c.decision, &c.entries);
    }
    for c in &carried {
        set_options(&mut updates, authored, &c.decision, &c.entries);
    }
    let candidate = if updates.is_empty() {
        authored.clone()
    } else {
        authored.with(&updates)
    };
    Ok(LandingProjection {
        candidate,
        updates,
        considered,
        carried,
        keys,
    })
}

/// Writes `entries` as the `options` of decision `id` into its update among `updates`, or into a
/// new one on the block `authored` holds.
fn set_options(updates: &mut Vec<Op>, authored: &Materialized, id: &BlockId, entries: &[String]) {
    let list = FieldValue::List(entries.iter().cloned().map(FieldValue::Str).collect());
    match find(updates, id) {
        Some(block) => {
            block.fields.insert("options".into(), list);
        }
        None => {
            let b = authored
                .get(id)
                .expect("the target decision is in the prospective canon");
            let mut with = b.clone();
            with.fields.insert("options".into(), list);
            updates.push(Op::Update {
                base: b.version_hash(),
                block: with,
            });
        }
    }
}

/// The block of the update of `id` among `updates`, if any: each block has one update.
fn find<'u>(updates: &'u mut [Op], id: &BlockId) -> Option<&'u mut rdy_model::Block> {
    updates.iter_mut().find_map(|op| match op {
        Op::Update { block, .. } if block.id == *id => Some(block),
        _ => None,
    })
}
